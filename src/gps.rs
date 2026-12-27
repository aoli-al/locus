//! Local GPSD, TCP NMEA receivers and GeoClue's static location file.

use crate::{Result, estimate::now, sources::Fix};
use std::fs::File;
use std::io::{ErrorKind, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::Path;
use std::time::{Duration, Instant};
use tz::UtcDateTime;

const WATCH: &[u8] = b"?WATCH={\"enable\":true,\"json\":true};\n";
const UNKNOWN_ERROR_M: f64 = 100.0;

pub fn static_file(path: &Path) -> Result<Fix> {
    const LIMIT: u64 = 16 * 1024;
    if !path.metadata()?.is_file() {
        return Err("expected a regular geolocation file".into());
    }
    let mut text = String::new();
    File::open(path)?
        .take(LIMIT + 1)
        .read_to_string(&mut text)?;
    if text.len() as u64 > LIMIT {
        return Err("geolocation file too large".into());
    }
    let values = text
        .lines()
        .map(|line| line.split('#').next().unwrap().trim())
        .filter(|line| !line.is_empty())
        .map(str::parse::<f64>)
        .collect::<std::result::Result<Vec<_>, _>>()?;
    let [latitude, longitude, altitude, accuracy] = values[..] else {
        return Err("expected latitude, longitude, altitude and accuracy on separate lines".into());
    };
    let fix = Fix {
        latitude,
        longitude,
        altitude: Some(altitude),
        accuracy,
        timestamp: now()? as u64,
        source: "static",
    };
    if !fix.valid() {
        return Err("invalid static location".into());
    }
    Ok(fix)
}

pub fn gpsd(address: &str) -> Result<Fix> {
    receive(address, WATCH, tpv)
}

pub fn nmea(address: &str) -> Result<Fix> {
    receive(address, &[], sentence)
}

fn receive(address: &str, request: &[u8], parse: fn(&str, i64) -> Option<Fix>) -> Result<Fix> {
    let mut stream = address
        .to_socket_addrs()?
        .take(4)
        .find_map(|addr| TcpStream::connect_timeout(&addr, Duration::from_secs(1)).ok())
        .ok_or("cannot connect to receiver")?;
    stream.set_write_timeout(Some(Duration::from_secs(1)))?;
    stream.write_all(request)?;
    // Bound both input and wall time, including a peer trickling incomplete lines.
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut buf = vec![0; 64 * 1024];
    let (mut start, mut end) = (0, 0);
    while end < buf.len() {
        let Some(timeout) = deadline.checked_duration_since(Instant::now()) else {
            break;
        };
        stream.set_read_timeout(Some(timeout))?;
        let n = match stream.read(&mut buf[end..]) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if matches!(e.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock) => break,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(e.into()),
        };
        for i in end..end + n {
            if buf[i] == b'\n' {
                if let Ok(line) = std::str::from_utf8(&buf[start..i])
                    && let Some(fix) = parse(line.trim_end_matches('\r'), now()?)
                    && fix.valid()
                {
                    return Ok(fix);
                }
                start = i + 1;
            }
        }
        end += n;
    }
    Err("receiver sent no fresh valid position".into())
}

fn integer_part(text: &str) -> Option<&str> {
    let Some((whole, digits)) = text.split_once('.') else {
        return Some(text);
    };
    (!digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())).then_some(whole)
}

fn fresh(timestamp: i64, now: i64) -> Option<u64> {
    (now - 120..=now + 10)
        .contains(&timestamp)
        .then_some(timestamp as u64)
}

fn iso8601(text: &str) -> Option<i64> {
    let s = integer_part(text.strip_suffix('Z')?)?;
    if s.len() != 19
        || !s.is_ascii()
        || &s[4..5] != "-"
        || &s[7..8] != "-"
        || &s[10..11] != "T"
        || &s[13..14] != ":"
        || &s[16..17] != ":"
    {
        return None;
    }
    Some(
        UtcDateTime::new(
            s[..4].parse().ok()?,
            s[5..7].parse().ok()?,
            s[8..10].parse().ok()?,
            s[11..13].parse().ok()?,
            s[14..16].parse().ok()?,
            s[17..].parse().ok()?,
            0,
        )
        .ok()?
        .unix_time(),
    )
}

fn tpv(line: &str, now: i64) -> Option<Fix> {
    let obj: serde_json::Value = serde_json::from_str(line).ok()?;
    let mode = obj["mode"].as_u64()?;
    if obj["class"] != "TPV"
        || !matches!(mode, 2 | 3)
        || obj
            .get("status")
            .is_some_and(|v| !matches!(v.as_u64(), Some(1..=4 | 6 | 9)))
    {
        return None;
    }
    let time = match obj.get("time") {
        Some(value) => iso8601(value.as_str()?)?,
        None => now,
    };
    let accuracy = match obj.get("eph") {
        Some(value) => value.as_f64()?,
        None => match (obj["epx"].as_f64(), obj["epy"].as_f64()) {
            (Some(x), Some(y)) if x >= 0.0 && y >= 0.0 => x.hypot(y),
            _ => UNKNOWN_ERROR_M,
        },
    };
    let altitude = if mode == 3 {
        obj["altMSL"].as_f64().or_else(|| obj["alt"].as_f64())
    } else {
        None
    };
    Some(Fix {
        latitude: obj["lat"].as_f64()?,
        longitude: obj["lon"].as_f64()?,
        altitude,
        accuracy,
        timestamp: fresh(time, now)?,
        source: "gpsd",
    })
}

fn nmea_time(clock: &str, date: Option<&str>, now: i64) -> Option<u64> {
    let clock = integer_part(clock)?;
    if clock.len() != 6 || !clock.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let hour: u8 = clock[..2].parse().ok()?;
    let minute: u8 = clock[2..4].parse().ok()?;
    let second: u8 = clock[4..].parse().ok()?;
    let timestamp = if let Some(d) = date {
        if d.len() != 6 || !d.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        UtcDateTime::new(
            2000 + d[4..].parse::<i32>().ok()?,
            d[2..4].parse().ok()?,
            d[..2].parse().ok()?,
            hour,
            minute,
            second,
            0,
        )
        .ok()?
        .unix_time()
    } else {
        // GGA carries only UTC time. Pick the closest day across midnight.
        let seconds = UtcDateTime::new(1970, 1, 1, hour, minute, second, 0)
            .ok()?
            .unix_time();
        now + (seconds - now + 43_200).rem_euclid(86_400) - 43_200
    };
    fresh(timestamp, now)
}

// NMEA encodes coordinates as unsigned degrees followed by decimal minutes.
fn coordinate(raw: &str, direction: &str, latitude: bool) -> Option<f64> {
    let width = if latitude { 2 } else { 3 };
    let whole = integer_part(raw)?;
    if whole.len() != width + 2 || !whole.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let degrees: f64 = raw[..width].parse().ok()?;
    let minutes: f64 = raw[width..].parse().ok()?;
    if minutes >= 60.0 {
        return None;
    }
    let value = degrees + minutes / 60.0;
    match (latitude, direction) {
        (true, "N") | (false, "E") => Some(value),
        (true, "S") | (false, "W") => Some(-value),
        _ => None,
    }
}

fn sentence(line: &str, now: i64) -> Option<Fix> {
    let (body, checksum) = line.strip_prefix('$')?.split_once('*')?;
    if !body.is_ascii()
        || checksum.len() != 2
        || !checksum.bytes().all(|b| b.is_ascii_hexdigit())
        || body.bytes().fold(0, |a, b| a ^ b) != u8::from_str_radix(checksum, 16).ok()?
    {
        return None;
    }
    let f: Vec<_> = body.split(',').collect();
    if f[0].len() != 5 || !f[0].bytes().all(|b| b.is_ascii_uppercase()) {
        return None;
    }
    let (pos, date, accuracy, altitude) = match &f[0][2..] {
        "GGA" if f.len() >= 11 && matches!(f[6], "1" | "2" | "3" | "4" | "5") => {
            let altitude = match (f[9], f[10]) {
                ("", _) => None,
                (height, "M") => Some(height.parse().ok()?),
                _ => return None,
            };
            // HDOP is dimensionless. Assume 10 m ranging error when converting to metres.
            let accuracy = if f[8].is_empty() {
                UNKNOWN_ERROR_M
            } else {
                let hdop: f64 = f[8].parse().ok()?;
                if !hdop.is_finite() || hdop <= 0.0 {
                    return None;
                }
                (hdop * 10.0).max(5.0)
            };
            (2, None, accuracy, altitude)
        }
        "RMC" if f.len() >= 10 && f[2] == "A" => {
            // Older NMEA versions omit the optional positioning mode.
            if !matches!(
                f.get(12).copied(),
                None | Some("" | "A" | "D" | "F" | "P" | "R")
            ) {
                return None;
            }
            (3, Some(f[9]), UNKNOWN_ERROR_M, None)
        }
        _ => return None,
    };
    Some(Fix {
        latitude: coordinate(f[pos], f[pos + 1], true)?,
        longitude: coordinate(f[pos + 2], f[pos + 3], false)?,
        altitude,
        accuracy,
        timestamp: nmea_time(f[1], date, now)?,
        source: "nmea",
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    fn mock(receiver: fn(&str) -> Result<Fix>, request: &[u8], data: &str) -> Result<Fix> {
        let listener = TcpListener::bind(("127.0.0.1", 0))?;
        let addr = listener.local_addr()?.to_string();
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let (mut peer, _) = listener.accept().unwrap();
                peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
                let mut received = vec![0; request.len()];
                peer.read_exact(&mut received).unwrap();
                assert_eq!(received, request);
                peer.write_all(data.as_bytes()).unwrap();
            });
            receiver(&addr)
        })
    }

    fn nmea_line(body: &str) -> String {
        let checksum = body.bytes().fold(0, |a, b| a ^ b);
        format!("${body}*{checksum:02X}")
    }

    #[test]
    fn gpsd_watch_skips_unusable_and_stale_reports() {
        let time = UtcDateTime::from_timespec(now().unwrap(), 0).unwrap();
        let data = format!(
            r#"{{"class":"VERSION"}}
{{"class":"TPV","mode":1,"lat":1,"lon":2}}
{{"class":"TPV","mode":3,"lat":1,"lon":2,"time":"2000-01-01T00:00:00Z"}}
{{"class":"TPV","mode":2,"lat":100,"lon":2}}
{{"class":"TPV","mode":3,"lat":-32.5,"lon":110.0,"epx":3,"epy":4,"altMSL":22,"time":"{time}"}}
"#
        );
        let fix = mock(gpsd, WATCH, &data).unwrap();
        assert_eq!((fix.latitude, fix.longitude), (-32.5, 110.0));
        assert_eq!(fix.altitude, Some(22.0));
        assert_eq!(fix.accuracy, 5.0);
        assert_eq!(fix.timestamp, time.unix_time() as u64);
    }

    #[test]
    fn nmea_gga_from_phone() {
        let now = UtcDateTime::from_timespec(now().unwrap(), 0).unwrap();
        let body = format!(
            "GNGGA,{:02}{:02}{:02}.000,3330.0,S,15112.0,E,1,08,1.5,81.0,M,0,M,,",
            now.hour(),
            now.minute(),
            now.second()
        );
        let data = format!("bad line\n{}\r\n", nmea_line(&body));
        let fix = mock(nmea, b"", &data).unwrap();
        assert_eq!((fix.latitude, fix.longitude), (-33.5, 151.2));
        assert_eq!(fix.altitude, Some(81.0));
        assert_eq!(fix.accuracy, 15.0);
    }

    #[test]
    fn no_result_for_oversized_or_incomplete_streams() {
        assert!(mock(nmea, &[], &"x".repeat(64 * 1024)).is_err());
        assert!(mock(gpsd, WATCH, r#"{"class":"TPV","mode":2,"lat":1,"lon":2}"#).is_err());
    }

    #[test]
    fn nmea_checks_status_checksum_age_and_units() {
        let midnight = iso8601("2026-01-01T00:00:00Z").unwrap();
        let rmc = nmea_line("GPRMC,235959,A,3745.0,N,12230.00,W,,,311225,,,A");
        let fix = sentence(&rmc, midnight).unwrap();
        assert_eq!((fix.latitude, fix.longitude), (37.75, -122.5));
        assert_eq!(fix.timestamp, midnight as u64 - 1);
        assert_eq!(nmea_time("235959", None, midnight), Some(fix.timestamp));
        assert!(sentence(&rmc, midnight + 86400).is_none());
        assert!(sentence(&rmc.replace("3745", "3746"), midnight).is_none());
        for bad in [
            "GPRMC,000000,V,3745.0,N,12230.0,W,,,010126,,,A",
            "GPRMC,000000,A,3745.0,N,12230.0,W,,,010126,,,N",
            "GPRMC,000000,A,3760.0,N,12230.0,W,,,010126,,,A",
            "GPGGA,000000,3745.0,N,12230.0,W,0,08,1,10,M,,",
            "GPGGA,000000,3745.0,E,12230.0,W,1,08,1,10,M,,",
            "GPGGA,000000,3745.0,N,12230.0,W,1,08,1,10,F,,",
        ] {
            assert!(sentence(&nmea_line(bad), midnight).is_none(), "{bad}");
        }
    }

    #[test]
    fn geoclue_static_format() {
        let path = std::env::temp_dir().join(format!("locus-geolocation-{}", std::process::id()));
        let mut file = File::create_new(&path).unwrap();
        writeln!(file, "# test\n 1.25 # latitude\n\n-2.5\n10\n50").unwrap();
        let fix = static_file(&path).unwrap();
        assert_eq!((fix.latitude, fix.longitude), (1.25, -2.5));
        assert_eq!((fix.altitude, fix.accuracy), (Some(10.0), 50.0));
        for bad in ["1\n2\n3", "1\n2\n3\n-1", "NaN\n2\n3\n4", "1\n181\n3\n4"] {
            std::fs::write(&path, bad).unwrap();
            assert!(static_file(&path).is_err());
        }
        std::fs::remove_file(&path).unwrap();
    }
}
