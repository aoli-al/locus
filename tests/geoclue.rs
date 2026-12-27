use dbus::Path;
use dbus::blocking::{Connection, stdintf::org_freedesktop_dbus::Properties};
use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const SERVICE: &str = "org.freedesktop.GeoClue2";
const MANAGER: &str = "org.freedesktop.GeoClue2.Manager";
const CLIENT: &str = "org.freedesktop.GeoClue2.Client";
const MANAGER_PATH: &str = "/org/freedesktop/GeoClue2/Manager";
const MISSING: &str = "org.freedesktop.DBus.Error.UnknownObject";
const TIMEOUT: Duration = Duration::from_secs(3);

struct Process(Child);

impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn wait_until(mut ready: impl FnMut() -> bool) {
    let deadline = Instant::now() + TIMEOUT;
    while !ready() {
        assert!(Instant::now() < deadline, "timed out waiting for D-Bus");
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn assert_denied<T: std::fmt::Debug>(result: Result<T, dbus::Error>) {
    assert_eq!(
        result.unwrap_err().name(),
        Some("org.freedesktop.DBus.Error.AccessDenied")
    );
}

fn private_bus() -> (Process, String) {
    let mut daemon = Process(
        Command::new("dbus-daemon")
            .args([
                "--config-file=tests/bus.conf",
                "--nofork",
                "--print-address=1",
            ])
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let stdout = BufReader::new(daemon.0.stdout.take().unwrap());
    let address = stdout.lines().next().unwrap().unwrap();
    assert!(address.starts_with("unix:"));
    (daemon, address)
}

#[test]
fn clients_are_private_and_disappear_with_their_owner() {
    let (_daemon, address) = private_bus();
    let _locus = Process(
        Command::new(env!("CARGO_BIN_EXE_locus"))
            .env("DBUS_SYSTEM_BUS_ADDRESS", &address)
            .args(["--geoclue", "--config", "tests/static.json"])
            .spawn()
            .unwrap(),
    );
    let owner = Connection::new_address(&address).unwrap();
    let other = Connection::new_address(&address).unwrap();
    let bus = owner.with_proxy("org.freedesktop.DBus", "/org/freedesktop/DBus", TIMEOUT);
    wait_until(|| {
        let (ready,): (bool,) = bus
            .method_call("org.freedesktop.DBus", "NameHasOwner", (SERVICE,))
            .unwrap();
        ready
    });

    let manager = owner.with_proxy(SERVICE, MANAGER_PATH, TIMEOUT);
    let client_path = |method: &str| -> Path<'static> {
        let (path,) = manager.method_call(MANAGER, method, ()).unwrap();
        path
    };
    let path = client_path("GetClient");
    assert_eq!(path, client_path("GetClient"));
    let extra = client_path("CreateClient");
    assert_ne!(path, extra);
    let foreign_manager = other.with_proxy(SERVICE, MANAGER_PATH, TIMEOUT);
    let (other_path,): (Path<'static>,) = foreign_manager
        .method_call(MANAGER, "GetClient", ())
        .unwrap();
    assert_ne!(path, other_path);

    let client = owner.with_proxy(SERVICE, path.clone(), TIMEOUT);
    client.set(CLIENT, "DesktopId", "org.example.Test").unwrap();
    assert!(client.get_all(CLIENT).unwrap().contains_key("DesktopId"));
    let foreign = other.with_proxy(SERVICE, path.clone(), TIMEOUT);
    assert_denied(foreign.get::<String>(CLIENT, "DesktopId"));
    assert_denied(foreign.get_all(CLIENT));
    assert_denied(foreign.set(CLIENT, "DesktopId", "other"));
    assert_denied::<()>(foreign_manager.method_call(MANAGER, "DeleteClient", (path,)));
    assert_eq!(
        client.get::<String>(CLIENT, "DesktopId").unwrap(),
        "org.example.Test"
    );

    let location = || client.get::<Path<'static>>(CLIENT, "Location").unwrap();
    assert_eq!(&*location(), "/");
    client.set(CLIENT, "RequestedAccuracyLevel", 4_u32).unwrap();
    let () = client.method_call(CLIENT, "Start", ()).unwrap();
    wait_until(|| &*location() != "/");
    assert!(manager.get::<bool>(MANAGER, "InUse").unwrap());
    let fix = owner.with_proxy(SERVICE, location(), TIMEOUT);
    let interface = "org.freedesktop.GeoClue2.Location";
    assert!(fix.get::<f64>(interface, "Accuracy").unwrap() >= 8000.0);
    assert_denied(
        other
            .with_proxy(SERVICE, location(), TIMEOUT)
            .get_all(interface),
    );
    let () = client.method_call(CLIENT, "Stop", ()).unwrap();
    assert!(!client.get::<bool>(CLIENT, "Active").unwrap());
    assert!(!manager.get::<bool>(MANAGER, "InUse").unwrap());

    let () = manager
        .method_call(MANAGER, "DeleteClient", (extra.clone(),))
        .unwrap();
    let removed = owner.with_proxy(SERVICE, extra, TIMEOUT);
    assert_eq!(removed.get_all(CLIENT).unwrap_err().name(), Some(MISSING));
    drop(owner);
    wait_until(|| foreign.get_all(CLIENT).unwrap_err().name() == Some(MISSING));
    other
        .with_proxy(SERVICE, other_path, TIMEOUT)
        .get_all(CLIENT)
        .unwrap();
}

#[test]
fn configured_sources_fall_back_without_exposing_coordinates() {
    let output = Command::new(env!("CARGO_BIN_EXE_locus"))
        .args(["--json", "--config", "tests/static.json"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["timezone"], "Asia/Tokyo");
    assert_eq!(report["responses"], 0);
    assert!(report.get("fix").is_none());
}
