//! JSON transport shared by opt-in HTTP location providers.
use crate::{Result, estimate, sources::Fix};
use curl::easy::{Easy, List};
use serde::Deserialize;
use serde_json::Value;
use std::net::{Ipv4Addr, SocketAddrV4};
use std::time::Duration;

const MAX_RESPONSE: usize = 64 * 1024;

fn request(url: &str, body: Option<&Value>) -> Result<Value> {
    let mut http = Easy::new();
    if let Some(rest) = url.strip_prefix("http://") {
        // Compare the complete authority, including any port. A prefix check
        // would also permit 127.0.0.1@another-host and 127.0.0.1.example.org.
        let host = rest.split(['/', '?', '#']).next().unwrap_or_default();
        if host != "127.0.0.1"
            && !host
                .parse::<SocketAddrV4>()
                .is_ok_and(|a| a.ip() == &Ipv4Addr::LOCALHOST)
        {
            return Err("plain HTTP is restricted to 127.0.0.1".into());
        }
        http.proxy("")?;
    } else if !url.starts_with("https://") {
        return Err("location providers require HTTPS".into());
    }

    http.url(url).map_err(|_| "invalid provider URL")?;
    http.follow_location(false)?;
    http.connect_timeout(Duration::from_secs(3))?;
    http.timeout(Duration::from_secs(8))?;
    http.useragent(concat!("locus/", env!("CARGO_PKG_VERSION")))?;
    let mut headers = List::new();
    headers.append("Accept: application/json")?;
    if let Some(body) = body {
        headers.append("Content-Type: application/json")?;
        http.post_fields_copy(&serde_json::to_vec(body)?)?;
    }
    http.http_headers(headers)?;

    let mut response = Vec::new();
    {
        let mut transfer = http.transfer();
        transfer.write_function(|chunk| {
            if response.len() + chunk.len() > MAX_RESPONSE {
                return Ok(0);
            }
            response.extend_from_slice(chunk);
            Ok(chunk.len())
        })?;
        // libcurl's detailed diagnostics can contain URLs with API keys.
        transfer
            .perform()
            .map_err(|e| format!("provider request failed: {}", e.description()))?;
    }
    let status = http.response_code()?;
    if !(200..300).contains(&status) {
        return Err(format!("provider returned HTTP {status}").into());
    }
    Ok(serde_json::from_slice(&response)?)
}

pub fn post(url: &str, body: &Value) -> Result<Value> {
    request(url, Some(body))
}

#[derive(Deserialize)]
struct GeoIp {
    success: Option<bool>,
    #[serde(alias = "lat")]
    latitude: f64,
    #[serde(alias = "lon")]
    longitude: f64,
    accuracy: Option<f64>,
}

pub fn geoip(url: &str) -> Result<Fix> {
    let data: GeoIp =
        serde_json::from_value(request(url, None)?).map_err(|_| "invalid GeoIP response")?;
    let accuracy = data.accuracy.unwrap_or(100_000.0);
    if data.success == Some(false)
        || !(-90.0..=90.0).contains(&data.latitude)
        || !(-180.0..=180.0).contains(&data.longitude)
        || accuracy <= 0.0
    {
        return Err("no valid GeoIP location".into());
    }
    Ok(Fix {
        latitude: data.latitude,
        longitude: data.longitude,
        accuracy,
        altitude: None,
        timestamp: estimate::now()?.try_into()?,
        source: "geoip",
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;
    use std::thread::{self, JoinHandle};

    fn server(status: &str, body: &str) -> (String, JoinHandle<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!(
            "http://{}/location?key=secret",
            listener.local_addr().unwrap()
        );
        let response = format!("HTTP/1.1 {status}\r\nConnection: close\r\n\r\n{body}");
        let worker = thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            let mut reader = BufReader::new(&socket);
            let mut headers = String::new();
            while !headers.ends_with("\r\n\r\n") {
                assert!(reader.read_line(&mut headers).unwrap() > 0);
            }
            let length = headers
                .lines()
                .find_map(|h| h.strip_prefix("Content-Length: "))
                .map_or(0, |v| v.parse().unwrap());
            let mut data = vec![0; length];
            reader.read_exact(&mut data).unwrap();
            let _ = socket.write_all(response.as_bytes());
            headers + &String::from_utf8(data).unwrap()
        });
        (url, worker)
    }

    #[test]
    fn posts_json_and_reads_geoip() {
        let (url, worker) = server("200 OK", r#"{"accuracy":12}"#);
        let payload = json!({"wifiAccessPoints":[]});
        assert_eq!(post(&url, &payload).unwrap()["accuracy"], 12);
        let request = worker.join().unwrap();
        assert!(request.starts_with("POST /location?key=secret "));
        assert!(request.contains("Content-Type: application/json"));
        assert!(request.ends_with(&payload.to_string()));

        let (url, worker) = server("200 OK", r#"{"lat":-20,"lon":45}"#);
        let fix = geoip(&url).unwrap();
        assert_eq!(
            (fix.latitude, fix.longitude, fix.accuracy),
            (-20.0, 45.0, 100_000.0)
        );
        assert!(worker.join().unwrap().starts_with("GET "));
        let (url, worker) = server(
            "200 OK",
            r#"{"success":true,"latitude":48.8,"longitude":2.4,"accuracy":75000}"#,
        );
        let fix = geoip(&url).unwrap();
        assert_eq!(
            (fix.latitude, fix.longitude, fix.accuracy),
            (48.8, 2.4, 75_000.0)
        );
        assert_eq!((fix.source, fix.altitude), ("geoip", None));
        assert!(fix.timestamp > 0);
        worker.join().unwrap();
    }

    #[test]
    fn rejects_invalid_locations_and_untrusted_transport() {
        for invalid in [
            r#"{"success":false,"latitude":10,"longitude":20}"#,
            r#"{"latitude":91,"longitude":20}"#,
            r#"{"lat":1,"lon":2,"accuracy":0}"#,
            r#"{"lat":1}"#,
        ] {
            let (url, worker) = server("200 OK", invalid);
            assert!(geoip(&url).is_err());
            worker.join().unwrap();
        }
        for url in [
            "file:///etc/passwd",
            "http://127.0.0.1@invalid/",
            "http://127.0.0.1.invalid/",
        ] {
            assert!(request(url, None).is_err());
        }
        for (status, body) in [
            ("302 Found", "{}".to_owned()),
            ("200 OK", " ".repeat(MAX_RESPONSE) + "{}"),
        ] {
            let (url, worker) = server(status, &body);
            let error = request(&url, None).unwrap_err();
            assert!(!error.to_string().contains("secret"));
            worker.join().unwrap();
        }
    }
}
