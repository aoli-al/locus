//! Read already available radio observations. Never initiate a scan or reconfigure a modem.
use crate::{
    Result, estimate,
    sources::{Fix, post},
};
use dbus::{
    arg::{PropMap, RefArg, Variant, prop_cast},
    blocking::{Connection, stdintf::org_freedesktop_dbus::ObjectManager},
};
use serde_json::{Value, json};
use std::{cmp::Reverse, collections::HashMap, time::Duration};

const TIMEOUT: Duration = Duration::from_secs(4);

fn request(key: &str, observations: Vec<Value>) -> Value {
    json!({(key): observations, "considerIp": false, "fallbacks": {"ipf": false}})
}

fn reply(value: &Value, source: &'static str) -> Result<Fix> {
    // Do not silently accept GeoIP from a server that ignored the request flags.
    if !value["fallback"].is_null() && value["fallback"] != "lacf" {
        return Err("unexpected radio location fallback".into());
    }
    let location = &value["location"];
    let latitude = location["lat"].as_f64().ok_or("missing latitude")?;
    let longitude = location["lng"].as_f64().ok_or("missing longitude")?;
    let accuracy = value["accuracy"].as_f64().ok_or("missing accuracy")?;
    if latitude.abs() > 90.0 || longitude.abs() > 180.0 || accuracy <= 0.0 {
        return Err("invalid radio location".into());
    }
    Ok(Fix {
        latitude,
        longitude,
        accuracy,
        altitude: None,
        timestamp: estimate::now()?.try_into()?,
        source,
    })
}

fn global_mac(mac: &str) -> bool {
    mac.len() == 17
        && mac
            .split(':')
            .all(|b| b.len() == 2 && b.bytes().all(|c| c.is_ascii_hexdigit()))
        && mac != "00:00:00:00:00:00"
        && u8::from_str_radix(&mac[..2], 16).is_ok_and(|first| first & 3 == 0)
}

fn wifi_body<'a>(aps: impl Iterator<Item = &'a PropMap>, uptime: i64) -> Result<Value> {
    let mut seen = HashMap::new();
    for ap in aps {
        let Some(mac) = prop_cast::<String>(ap, "HwAddress").filter(|m| global_mac(m)) else {
            continue;
        };
        let mac = mac.to_ascii_lowercase();
        let Some(ssid) = prop_cast::<Vec<u8>>(ap, "Ssid") else {
            continue;
        };
        if ssid.is_empty() || ssid.to_ascii_lowercase().ends_with(b"_nomap") {
            // Exclude the address even if another adapter reports a different name.
            seen.insert(mac, None);
            continue;
        }
        // LastSeen uses CLOCK_BOOTTIME, like /proc/uptime, so suspend counts too.
        let Some(&last) = prop_cast::<i32>(ap, "LastSeen") else {
            continue;
        };
        if last < 0 || !(0..=180).contains(&(uptime - i64::from(last))) {
            continue;
        }
        let Some(&strength) = prop_cast::<u8>(ap, "Strength") else {
            continue;
        };
        if let Some(best) = seen.entry(mac).or_insert(Some(0u8)) {
            *best = (*best).max(strength.min(100));
        }
    }
    let mut points: Vec<_> = seen
        .into_iter()
        .filter_map(|(mac, strength)| Some((Reverse(strength?), mac)))
        .collect();
    if points.len() < 2 {
        return Err("need two recent eligible Wi-Fi access points".into());
    }
    points.sort_unstable();
    let observations = points
        .into_iter()
        .take(20)
        .map(|(Reverse(strength), mac)| {
            // Approximate dBm by inverting NetworkManager's -100 to -40 dBm scale.
            let dbm = i16::from(strength) * 60 / 100 - 100;
            json!({"macAddress": mac, "signalStrength": dbm})
        })
        .collect();
    Ok(request("wifiAccessPoints", observations))
}

pub fn wifi(url: &str) -> Result<Fix> {
    let bus = Connection::new_system()?;
    let devices = bus
        .with_proxy(
            "org.freedesktop.NetworkManager",
            "/org/freedesktop",
            TIMEOUT,
        )
        .get_managed_objects()?;
    let aps = devices
        .values()
        .filter_map(|obj| obj.get("org.freedesktop.NetworkManager.AccessPoint"));
    let uptime = std::fs::read_to_string("/proc/uptime")?;
    let seconds = uptime
        .split_once('.')
        .ok_or("invalid system uptime")?
        .0
        .parse()?;
    reply(&post(url, &wifi_body(aps, seconds)?)?, "wifi")
}

// MMModemAccessTechnology bits and MM_MODEM_LOCATION_SOURCE_3GPP_LAC_CI.
const GSM: u32 = 0b1111 << 1; // GSM through EDGE
const UMTS: u32 = 0b11111 << 5; // UMTS through HSPA+
const LTE: u32 = (1 << 14) | (1 << 16) | (1 << 17); // LTE, Cat-M, NB-IoT
const LAC_CI: u32 = 1;

fn tower(access: u32, location: &str) -> Option<Value> {
    // ModemManager supplies "MCC,MNC,LAC,CI[,TAC]". Only MCC and MNC are decimal.
    let mut fields = location.split(',');
    let mcc = fields.next()?.parse::<u16>().ok()?;
    let mnc = fields.next()?.parse::<u16>().ok()?;
    let lac = fields.next()?;
    let id = u32::from_str_radix(fields.next()?, 16).ok()?;
    let tac = fields.next();
    let (radio, area) = if access & LTE != 0 {
        ("lte", tac.unwrap_or(lac))
    } else if access & UMTS != 0 {
        ("wcdma", lac)
    } else if access & GSM != 0 && id <= 0xffff {
        ("gsm", lac)
    } else {
        return None;
    };
    let area = u16::from_str_radix(area, 16).ok()?;
    if !(1..=999).contains(&mcc)
        || mnc > 999
        || area == 0
        || area == 0xffff
        || !(1..=0xfff_ffff).contains(&id)
    {
        return None;
    }
    Some(json!({
        "radioType": radio, "mobileCountryCode": mcc, "mobileNetworkCode": mnc,
        "locationAreaCode": area, "cellId": id,
    }))
}

pub fn cellular(url: &str) -> Result<Fix> {
    const MM: &str = "org.freedesktop.ModemManager1";
    const LOCATION: &str = "org.freedesktop.ModemManager1.Modem.Location";
    type Locations = HashMap<u32, Variant<Box<dyn RefArg>>>;
    let bus = Connection::new_system()?;
    let modems = bus
        .with_proxy(MM, "/org/freedesktop/ModemManager1", TIMEOUT)
        .get_managed_objects()?;
    let mut towers = Vec::new();
    for (path, obj) in modems {
        let Some(modem) = obj.get("org.freedesktop.ModemManager1.Modem") else {
            continue;
        };
        let Some(&access) = prop_cast::<u32>(modem, "AccessTechnologies") else {
            continue;
        };
        if !obj.contains_key(LOCATION) || access & (GSM | UMTS | LTE) == 0 {
            continue;
        }
        let (locations,): (Locations,) =
            bus.with_proxy(MM, path, TIMEOUT)
                .method_call(LOCATION, "GetLocation", ())?;
        if let Some(data) = locations.get(&LAC_CI).and_then(|v| v.0.as_str())
            && let Some(cell) = tower(access, data)
        {
            towers.push(cell);
        }
    }
    if towers.is_empty() {
        return Err("no 3GPP cell location available from ModemManager".into());
    }
    reply(&post(url, &request("cellTowers", towers))?, "cellular")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ap(mac: &str, ssid: &[u8], last: i32, strength: u8) -> PropMap {
        let mut ap = PropMap::new();
        ap.insert("HwAddress".into(), Variant(Box::new(mac.to_owned())));
        ap.insert("Ssid".into(), Variant(Box::new(ssid.to_vec())));
        ap.insert("LastSeen".into(), Variant(Box::new(last)));
        ap.insert("Strength".into(), Variant(Box::new(strength)));
        ap
    }

    #[test]
    fn wifi_filters_before_upload_and_never_sends_ssids() {
        let aps = [
            ap("00:11:22:33:44:aa", b"One", 500, 30),
            ap("00:11:22:33:44:AA", b"One", 499, 80),
            ap("02:11:22:33:44:55", b"local", 500, 90),
            ap("01:11:22:33:44:55", b"multicast", 500, 90),
            ap("04:11:22:33:44:55", b"\xff_NoMap", 500, 90),
            ap("04:11:22:33:44:56", b"", 500, 90),
            ap("04:11:22:33:44:57", b"yesterday", 5, 90),
            ap("04:11:22:33:44:58", b"Two", 500, 50),
        ];
        assert!(wifi_body(aps[..7].iter(), 500).is_err());
        assert_eq!(
            wifi_body(aps.iter(), 500).unwrap(),
            json!({
                "wifiAccessPoints": [
                    {"macAddress": "00:11:22:33:44:aa", "signalStrength": -52},
                    {"macAddress": "04:11:22:33:44:58", "signalStrength": -70},
                ],
                "considerIp": false, "fallbacks":{"ipf": false}
            })
        );
    }

    #[test]
    fn cellular_decodes_3gpp_and_uses_tracking_area_for_lte() {
        let cell = tower(1 << 5, "310,01,AB,10001").unwrap();
        assert_eq!(
            request("cellTowers", vec![cell]),
            json!({
                "cellTowers": [{"radioType":"wcdma", "mobileCountryCode":310, "mobileNetworkCode":1,
                    "locationAreaCode":171, "cellId":65537}],
                "considerIp":false, "fallbacks":{"ipf":false}
            })
        );
        let lte = tower(1 << 14, "310,260,0,ABCD,1AF").unwrap();
        assert_eq!(lte["locationAreaCode"], 0x1af);
        assert_eq!(lte["radioType"], "lte");
        assert_eq!(tower(1 << 1, "234,15,A,1234").unwrap()["radioType"], "gsm");
        assert!(tower(1 << 15, "310,260,0,ABCD,1AF").is_none());
        assert!(tower(UMTS, "310,260,0,0").is_none());
        assert!(tower(LTE, "310,260").is_none());
    }

    #[test]
    fn accepts_valid_location_but_rejects_ip_fallback_and_bad_replies() {
        let mut data = json!({"location":{"lat":45.25,"lng":-77.5}, "accuracy": 100});
        let fix = reply(&data, "wifi").unwrap();
        assert_eq!(
            (fix.latitude, fix.longitude, fix.accuracy),
            (45.25, -77.5, 100.0)
        );
        data["fallback"] = json!("ipf");
        assert!(reply(&data, "wifi").is_err());
        data["fallback"] = Value::Null;
        data["location"]["lat"] = json!(-91.0);
        assert!(reply(&data, "wifi").is_err());
        assert!(reply(&json!({}), "cellular").is_err());
    }
}
