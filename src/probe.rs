//! Time fresh TCP handshakes without sending application data.

use serde::Deserialize;
use std::collections::HashSet;
use std::io;
use std::net::{IpAddr, SocketAddr, TcpStream, ToSocketAddrs};
use std::path::Path;
use std::process::Command;
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, Instant};

const WORKERS: usize = 12;
const PORT: u16 = 443;

#[derive(Debug, Clone, Copy)]
pub struct Landmark {
    pub host: &'static str,
    pub latitude: f64,
    pub longitude: f64,
    pub city: &'static str,
}

#[derive(Debug, Clone, Copy)]
pub struct Reading {
    pub landmark: Landmark,
    pub ms: f64,
    pub remote: IpAddr,
    pub local: IpAddr,
}

#[derive(Deserialize)]
struct Interface {
    ifname: String,
    addr_info: Vec<Address>,
}

#[derive(Deserialize)]
struct Address {
    local: IpAddr,
}

// Inspect actual source addresses. An idle Tailscale interface is harmless.
fn physical_addresses(
    interfaces: Vec<Interface>,
    is_physical: impl Fn(&str) -> bool,
) -> HashSet<IpAddr> {
    interfaces
        .into_iter()
        .filter(|i| is_physical(&i.ifname))
        .flat_map(|i| i.addr_info.into_iter().map(|address| address.local))
        .collect()
}

pub fn physical_network(readings: &[Reading]) -> crate::Result<bool> {
    let output = Command::new("ip")
        .args(["-j", "address", "show"])
        .output()?;
    if !output.status.success() {
        return Err(format!(
            "ip failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )
        .into());
    }
    let interfaces = serde_json::from_slice(&output.stdout)?;
    let physical = physical_addresses(interfaces, |name| {
        Path::new("/sys/class/net")
            .join(name)
            .join("device")
            .exists()
    });
    Ok(readings.iter().all(|r| physical.contains(&r.local)))
}

pub fn landmarks() -> Vec<Landmark> {
    include_str!("../data/landmarks.csv")
        .lines()
        .skip(1)
        .map(|line| {
            let [host, latitude, longitude, city]: [&str; 4] = line
                .split(',')
                .collect::<Vec<_>>()
                .try_into()
                .expect("invalid landmark row");
            Landmark {
                host,
                latitude: latitude.parse().expect("invalid latitude"),
                longitude: longitude.parse().expect("invalid longitude"),
                city,
            }
        })
        .collect()
}

// DNS answers are untrusted. Keep only public unicast destinations, excluding
// the IANA special-purpose ranges. IpAddr::is_global is still unstable.
fn public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            !v4.is_private()
                && !v4.is_link_local()
                && !v4.is_documentation()
                && !matches!(
                    v4.octets(),
                    [0 | 127 | 224.., ..]
                        | [100, 64..=127, ..]
                        | [192, 0, 0, _]
                        | [192, 31, 196, _]
                        | [192, 52, 193, _]
                        | [192, 88, 99, _]
                        | [192, 175, 48, _]
                        | [198, 18..=19, ..]
                )
        }
        IpAddr::V6(v6) => {
            // Only native global unicast (2000::/3). This also excludes
            // mapped IPv4, NAT64, local and multicast destinations.
            matches!(v6.segments()[0], 0x2000..=0x3fff)
                && !matches!(
                    v6.segments(),
                    [0x2001, 0..=0x1ff | 0xdb8, ..]
                        | [0x2002, ..]
                        | [0x2620, 0x4f, 0x8000, ..]
                        | [0x3fff, 0..=0xfff, ..]
                )
        }
    }
}

fn connect(landmark: Landmark, remote: IpAddr) -> Option<Reading> {
    let addr = SocketAddr::new(remote, PORT);
    let start = Instant::now();
    let stream = TcpStream::connect_timeout(&addr, Duration::from_secs(1)).ok()?;
    let ms = start.elapsed().as_secs_f64() * 1000.0;
    let local = stream.local_addr().ok()?.ip();
    Some(Reading {
        landmark,
        ms,
        remote,
        local,
    })
}

// Preserve resolver preference and try at most one public address per family.
fn first_reading(
    answers: io::Result<impl Iterator<Item = SocketAddr>>,
    mut probe: impl FnMut(IpAddr) -> Option<Reading>,
) -> Option<Reading> {
    let mut tried = [false; 2];
    for addr in answers.ok()? {
        let family = usize::from(addr.is_ipv6());
        if tried[family] || !public(addr.ip()) {
            continue;
        }
        tried[family] = true;
        if let Some(reading) = probe(addr.ip()) {
            return Some(reading);
        }
    }
    None
}

// Reuse the resolved address, never the connection. Queueing adds latency.
fn refine(best: &mut Reading, mut probe: impl FnMut(Landmark, IpAddr) -> Option<Reading>) {
    for _ in 0..3 {
        let Some(next) = probe(best.landmark, best.remote) else {
            break;
        };
        if next.ms < best.ms {
            *best = next;
        }
    }
}

pub fn measure() -> Vec<Reading> {
    let queue = Mutex::new(landmarks().into_iter());
    let results = Mutex::new(Vec::new());
    thread::scope(|scope| {
        for _ in 0..WORKERS {
            scope.spawn(|| {
                for site in std::iter::from_fn(|| queue.lock().unwrap().next()) {
                    let answers = (site.host, PORT).to_socket_addrs();
                    if let Some(r) = first_reading(answers, |ip| connect(site, ip)) {
                        results.lock().unwrap().push(r);
                    }
                }
            });
        }
    });

    // Spend extra connections only on the fastest sites from the first pass.
    let mut readings = results.into_inner().unwrap();
    readings.sort_by(|a, b| a.ms.total_cmp(&b.ms));
    thread::scope(|scope| {
        for reading in readings.iter_mut().take(WORKERS) {
            scope.spawn(|| refine(reading, connect));
        }
    });
    readings.sort_by(|a, b| a.ms.total_cmp(&b.ms));
    readings
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn virtual_path_is_excluded_even_with_physical_link_up() {
        let interfaces = serde_json::from_str(
            r#"[
            {"ifname":"wifi", "addr_info":[{"local":"192.168.0.2"}]},
            {"ifname":"tailscale0", "addr_info":[{"local":"100.64.0.1"}]}
        ]"#,
        )
        .unwrap();
        let addresses = physical_addresses(interfaces, |name| name == "wifi");
        assert_eq!(addresses, HashSet::from([IpAddr::from([192, 168, 0, 2])]));
    }

    #[test]
    fn catalog() {
        let mut hosts = HashSet::new();
        let mut cities = HashSet::new();
        for site in landmarks() {
            assert!(!site.host.is_empty() && hosts.insert(site.host));
            assert!(!site.city.is_empty() && cities.insert(site.city));
            assert!(site.latitude.abs() <= 90.0 && site.longitude.abs() <= 180.0);
        }
    }

    #[test]
    fn skip_nonpublic_addresses() {
        let blocked = "
            0.0.0.0 10.1.2.3 100.64.1.2 127.0.0.1 169.254.169.254 172.16.1.1
            192.168.1.1 192.0.2.1 198.19.1.1 224.0.0.1 255.255.255.255
            :: ::1 ::ffff:127.0.0.1 64:ff9b::a00:1 2001:db8::1 2002:a00:1::
            3fff::1 fc00::1 fe80::1 ff02::1";
        for ip in blocked.split_ascii_whitespace() {
            assert!(!public(ip.parse().unwrap()), "{ip}");
        }
    }

    #[test]
    fn dns_failure_skips_landmark() {
        let answers = Err::<std::iter::Empty<SocketAddr>, _>(io::Error::other("DNS"));
        assert!(first_reading(answers, |_| panic!("unexpected probe")).is_none());
    }

    #[test]
    fn fallback_tries_each_family_once() {
        let answers = [
            "127.0.0.1",
            "2606:4700:4700::1111",
            "2001:4860:4860::8888",
            "1.1.1.1",
        ]
        .into_iter()
        .map(|ip| SocketAddr::new(ip.parse().unwrap(), PORT));
        let mut attempts = Vec::new();
        let result = first_reading(Ok(answers), |remote| {
            attempts.push(remote.to_string());
            remote.is_ipv4().then(|| Reading {
                landmark: landmarks()[0],
                ms: 10.0,
                remote,
                local: "10.0.0.1".parse().unwrap(),
            })
        });
        assert_eq!(attempts, ["2606:4700:4700::1111", "1.1.1.1"]);
        assert_eq!(result.unwrap().ms, 10.0);
    }

    #[test]
    fn refinement_keeps_fastest_success() {
        let mut best = Reading {
            landmark: landmarks()[0],
            ms: 50.0,
            remote: "1.1.1.1".parse().unwrap(),
            local: "10.0.0.1".parse().unwrap(),
        };
        let initial = best;
        let mut samples = [15.0, 50.0].into_iter();
        refine(&mut best, |_, ip| {
            assert_eq!(ip, initial.remote);
            samples.next().map(|ms| Reading { ms, ..initial })
        });
        assert_eq!(best.ms, 15.0);
    }
}
