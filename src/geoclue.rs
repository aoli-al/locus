//! GeoClue2 compatibility. The system bus policy selects trusted Unix users.
//! Client and location objects are private to one unique D-Bus connection.

use crate::{
    Result,
    sources::{self, Fix, Source},
};
use dbus::{
    Message, MessageType, MethodErr, Path,
    arg::{PropMap, RefArg, Variant},
    blocking::{Connection, stdintf::org_freedesktop_dbus::RequestNameReply},
    channel::Sender,
};
use dbus_crossroads::{Context, Crossroads, IfaceToken};
use std::{
    cell::RefCell,
    collections::BTreeMap,
    thread,
    time::{Duration, SystemTime},
};

const NAME: &str = "org.freedesktop.GeoClue2";
const MANAGER: &str = "/org/freedesktop/GeoClue2/Manager";
const CLIENT: &str = "org.freedesktop.GeoClue2.Client";
const CLIENT_PREFIX: &str = "/org/freedesktop/GeoClue2/Client/";
type Object = Path<'static>;

#[derive(Default)]
struct Manager {
    owners: BTreeMap<Object, String>,
    serial: u64,
    in_use: bool,
}

#[derive(Default)]
struct Client {
    desktop_id: String,
    requested: u32,
    seconds: u32,
    meters: u32,
    active: bool,
    current: Object,
    previous: Object,
    last: Option<Fix>,
    serial: u64,
}

fn manager(cr: &mut Crossroads) -> &mut Manager {
    cr.data_mut(&MANAGER.into()).unwrap()
}

fn denied() -> MethodErr {
    (
        "org.freedesktop.DBus.Error.AccessDenied",
        "Private GeoClue client",
    )
        .into()
}

fn remove(cr: &mut Crossroads, path: &Object) {
    manager(cr).owners.remove(path);
    if let Some(client) = cr.remove::<Client>(path) {
        for location in [client.current, client.previous] {
            if &*location != "/" {
                cr.remove::<Fix>(&location);
            }
        }
    }
}

fn client_path(
    ctx: &Context,
    cr: &mut Crossroads,
    token: IfaceToken<Client>,
    reuse: bool,
) -> std::result::Result<(Object,), MethodErr> {
    let sender = ctx.message().sender().ok_or_else(denied)?.to_string();
    let manager = manager(cr);
    if reuse && let Some((path, _)) = manager.owners.iter().find(|(_, name)| **name == sender) {
        return Ok((path.clone(),));
    }
    if manager.owners.len() >= 256 {
        return Err(MethodErr::failed("Too many GeoClue clients"));
    }
    manager.serial += 1;
    let path = Object::from(format!("{CLIENT_PREFIX}{}", manager.serial));
    manager.owners.insert(path.clone(), sender);
    cr.insert(
        path.clone(),
        &[token],
        Client {
            requested: 4,
            ..Client::default()
        },
    );
    Ok((path,))
}

fn changed(path: &Object, iface: &str, key: &str, value: impl RefArg + 'static) -> Message {
    let props = PropMap::from([(key.to_owned(), Variant(Box::new(value) as Box<dyn RefArg>))]);
    Message::new_signal(
        path.to_string(),
        "org.freedesktop.DBus.Properties",
        "PropertiesChanged",
    )
    .unwrap()
    .append3(iface, props, Vec::<String>::new())
}

fn register(cr: &mut Crossroads, accuracy: u32) -> IfaceToken<Fix> {
    let token = cr.register::<Client, _, _>(CLIENT, |b| {
        b.property("DesktopId")
            .get(|_, c| Ok(c.desktop_id.clone()))
            .set(|_, c, value: String| {
                if value.len() > 255 {
                    return Err(MethodErr::invalid_arg("DesktopId"));
                }
                c.desktop_id = value.clone();
                Ok(Some(value))
            });
        b.property("RequestedAccuracyLevel")
            .get(|_, c| Ok(c.requested))
            .set(|_, c, v| {
                c.requested = v;
                Ok(Some(v))
            });
        b.property("TimeThreshold")
            .get(|_, c| Ok(c.seconds))
            .set(|_, c, v| {
                c.seconds = v;
                Ok(Some(v))
            });
        b.property("DistanceThreshold")
            .get(|_, c| Ok(c.meters))
            .set(|_, c, v| {
                c.meters = v;
                Ok(Some(v))
            });
        b.property("Active").get(|_, c| Ok(c.active));
        b.property("Location").get(|_, c| Ok(c.current.clone()));
        b.signal::<(Object, Object), _>("LocationUpdated", ("old", "new"));
        for (method, active) in [("Start", true), ("Stop", false)] {
            b.method(method, (), (), move |ctx, c, ()| {
                if active && c.desktop_id.is_empty() {
                    return Err(MethodErr::invalid_arg("Set DesktopId before Start"));
                }
                if c.active != active {
                    c.active = active;
                    c.last = None;
                    ctx.push_msg(changed(ctx.path(), CLIENT, "Active", active));
                }
                Ok(())
            });
        }
    });
    let mgr = cr.register::<Manager, _, _>("org.freedesktop.GeoClue2.Manager", |b| {
        b.property("InUse").get(|_, m| Ok(m.in_use));
        b.property("AvailableAccuracyLevel")
            .get(move |_, _| Ok(accuracy));
        for (name, reuse) in [("GetClient", true), ("CreateClient", false)] {
            b.method_with_cr(name, (), ("client",), move |ctx, cr, ()| {
                client_path(ctx, cr, token, reuse)
            });
        }
        b.method_with_cr(
            "DeleteClient",
            ("client",),
            (),
            |ctx, cr, (path,): (Object,)| {
                let owner = manager(cr)
                    .owners
                    .get(&path)
                    .ok_or_else(|| MethodErr::no_path(&path))?;
                if ctx.message().sender().as_deref() != Some(owner.as_str()) {
                    return Err(denied());
                }
                remove(cr, &path);
                Ok(())
            },
        );
        b.method("AddAgent", ("id",), (), |_, _, (_id,): (String,)| {
            Err::<(), _>(
                (
                    "org.freedesktop.DBus.Error.NotSupported",
                    "Locus uses system bus access policy",
                )
                    .into(),
            )
        });
    });
    cr.insert(MANAGER, &[mgr], Manager::default());
    cr.register::<Fix, _, _>("org.freedesktop.GeoClue2.Location", |b| {
        b.property("Latitude").get(|_, f| Ok(f.latitude));
        b.property("Longitude").get(|_, f| Ok(f.longitude));
        b.property("Accuracy").get(|_, f| Ok(f.accuracy));
        b.property("Altitude")
            .get(|_, f| Ok(f.altitude.unwrap_or(f64::MIN)));
        b.property("Speed").get(|_, _| Ok(-1.0_f64));
        b.property("Heading").get(|_, _| Ok(-1.0_f64));
        b.property("Description")
            .get(|_, f| Ok(format!("Locus ({})", f.source)));
        b.property("Timestamp").get(|_, f| Ok((f.timestamp, 0_u64)));
    })
}

fn dispatch(cr: &mut Crossroads, bus: &Connection, msg: Message) {
    let Some(sender) = msg.sender().map(|s| s.into_static()) else {
        return;
    };
    if msg.msg_type() == MessageType::Signal
        && &*sender == "org.freedesktop.DBus"
        && msg.member().as_deref() == Some("NameOwnerChanged")
        && let Ok((name, _, "")) = msg.read3::<&str, &str, &str>()
        && name.starts_with(':')
    {
        for (path, owner) in manager(cr).owners.clone() {
            if owner == name {
                remove(cr, &path);
            }
        }
    }
    if msg.msg_type() != MessageType::MethodCall {
        return;
    }
    // Check ownership before dispatch, including Properties.GetAll and Set.
    if let Some(path) = msg.path()
        && path.starts_with(CLIENT_PREFIX)
    {
        let parent = path.split("/Location/").next().unwrap();
        let owner = manager(cr).owners.get(&Object::from(parent.to_owned()));
        if owner.is_none_or(|s| s != &*sender) {
            let err = if owner.is_none() {
                MethodErr::no_path(&path)
            } else {
                denied()
            };
            let _ = bus.send(err.to_message(&msg));
            return;
        }
    }
    let replies = RefCell::new(Vec::new());
    let _ = cr.handle_message(msg, &replies);
    for mut reply in replies.into_inner() {
        if reply.msg_type() == MessageType::Signal {
            reply.set_destination(Some(sender.clone()));
        }
        let _ = bus.send(reply);
    }
}

// GeoClue clients can request less precision than the receiver supplies.
// Treat this as a preference. Access control is by Unix user, not DesktopId.
fn limit_precision(mut fix: Fix, level: u32) -> Fix {
    let step = match level {
        0..=3 => 1.0,
        4 => 0.1,
        5 => 0.01,
        6..=7 => 0.001,
        _ => return fix,
    };
    let original = fix;
    fix.latitude = (fix.latitude / step).round() * step;
    fix.longitude = (fix.longitude / step).round() * step;
    fix.accuracy = (fix.accuracy + fix.distance_m(original)).max(step * 80_000.0);
    fix.altitude = None;
    fix
}

fn publish(cr: &mut Crossroads, bus: &Connection, token: IfaceToken<Fix>, fix: Fix) {
    for (path, owner) in manager(cr).owners.clone() {
        let c = cr.data_mut::<Client>(&path).unwrap();
        let fix = limit_precision(fix, c.requested);
        if !c.active
            || c.last.is_some_and(|old| {
                fix.timestamp == old.timestamp
                    || fix.timestamp.saturating_sub(old.timestamp) < u64::from(c.seconds)
                    || old.distance_m(fix) < f64::from(c.meters)
            })
        {
            continue;
        }
        c.serial += 1;
        let new = Object::from(format!("{path}/Location/{}", c.serial));
        let old = std::mem::replace(&mut c.current, new.clone());
        let retired = std::mem::replace(&mut c.previous, old.clone());
        c.last = Some(fix);
        if &*retired != "/" {
            cr.remove::<Fix>(&retired);
        }
        cr.insert(new.clone(), &[token], fix);
        for mut signal in [
            changed(&path, CLIENT, "Location", new.clone()),
            Message::new_signal(path.to_string(), CLIENT, "LocationUpdated")
                .unwrap()
                .append2(old, new),
        ] {
            signal.set_destination(Some(owner.as_str().into()));
            let _ = bus.send(signal);
        }
    }
}

pub fn serve(sources: Vec<Source>) -> Result<()> {
    let bus = Connection::new_system()?;
    bus.add_match_no_cb("type='signal',sender='org.freedesktop.DBus',interface='org.freedesktop.DBus',member='NameOwnerChanged'")?;
    if bus.request_name(NAME, false, false, true)? != RequestNameReply::PrimaryOwner {
        return Err("another service already owns org.freedesktop.GeoClue2".into());
    }
    let mut cr = Crossroads::new();
    let accuracy = sources
        .iter()
        .map(|s| match s {
            Source::Latency | Source::Geoip { .. } => 1,
            Source::Cellular { .. } => 4,
            Source::Wifi { .. } => 5,
            _ => 8,
        })
        .max()
        .unwrap_or(0);
    let token = register(&mut cr, accuracy);
    // Wall time includes suspend. A client waking up in another city should
    // not be handed a pre-flight location from the shared cache.
    let mut next = SystemTime::now();
    let mut worker: Option<thread::JoinHandle<Option<Fix>>> = None;
    let mut cached = None;
    loop {
        // Sleep on D-Bus while idle. Probing runs off the dispatch thread so
        // clients can stop and disconnect even during a slow DNS lookup.
        let timeout = if worker.is_some() {
            Duration::from_millis(100)
        } else if manager(&mut cr).in_use {
            next.duration_since(SystemTime::now())
                .unwrap_or_default()
                .min(Duration::from_secs(60))
        } else {
            Duration::from_secs(3600)
        };
        if let Some(msg) = bus.channel().blocking_pop_message(timeout)? {
            dispatch(&mut cr, &bus, msg);
        }
        let mut active = false;
        let mut waiting = false;
        for path in manager(&mut cr).owners.clone().keys() {
            let c = cr.data_mut::<Client>(path).unwrap();
            active |= c.active;
            waiting |= c.active && c.last.is_none();
        }
        if manager(&mut cr).in_use != active {
            manager(&mut cr).in_use = active;
            let _ = bus.send(changed(
                &MANAGER.into(),
                "org.freedesktop.GeoClue2.Manager",
                "InUse",
                active,
            ));
        }
        if worker.as_ref().is_some_and(|w| w.is_finished()) {
            cached = worker
                .take()
                .unwrap()
                .join()
                .map_err(|_| "provider worker failed")?;
            let interval = match cached.map(|f| f.source) {
                Some("gpsd" | "nmea") => 5,
                Some("static") => 15,
                Some("wifi" | "cellular") | None => 60,
                _ => 300,
            };
            next = SystemTime::now() + Duration::from_secs(interval);
            if let Some(fix) = cached {
                publish(&mut cr, &bus, token, fix);
            }
        } else if active && worker.is_none() {
            if SystemTime::now() >= next {
                let providers = sources.clone();
                worker = Some(thread::spawn(move || match sources::locate(&providers) {
                    Ok(report) => report.fix,
                    Err(e) => {
                        eprintln!("locus: {e}");
                        None
                    }
                }));
            } else if waiting && let Some(fix) = cached {
                publish(&mut cr, &bus, token, fix);
            }
        }
        bus.channel().flush();
    }
}
