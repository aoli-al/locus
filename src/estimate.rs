//! Fit handshake delays to inhabited places with known IANA timezones.

use crate::{Report, Result, Status, probe::Reading, sources::Fix};
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

const EARTH_RADIUS_KM: f64 = 6371.0;
// Light covers ~204 km/ms in fibre. A handshake includes the return trip.
const MAX_KM_PER_MS: f64 = 102.0;
const METRO_SLACK_KM: f64 = 80.0;
// Typical network paths are longer than great circles. This is a fit parameter.
const TYPICAL_KM_PER_MS: f64 = 70.0;
const FIT_COUNT: usize = 10;
// Heuristics on the loss scale below, not calibrated probabilities.
const MAX_MEAN_LOSS: f64 = 1.2;
const MIN_CLOCK_MARGIN: f64 = 2.5;

#[derive(Clone, Copy)]
struct Point(f64, f64, f64);

impl Point {
    fn new(latitude: f64, longitude: f64) -> Self {
        let (sin_lat, cos_lat) = latitude.to_radians().sin_cos();
        let (sin_lon, cos_lon) = longitude.to_radians().sin_cos();
        Self(cos_lat * cos_lon, cos_lat * sin_lon, sin_lat)
    }

    fn distance(self, other: Point) -> f64 {
        let chord =
            ((self.0 - other.0).powi(2) + (self.1 - other.1).powi(2) + (self.2 - other.2).powi(2))
                .sqrt();
        2.0 * EARTH_RADIUS_KM * (chord / 2.0).min(1.0).asin()
    }
}

impl Fix {
    pub fn distance_m(self, other: Self) -> f64 {
        Point::new(self.latitude, self.longitude)
            .distance(Point::new(other.latitude, other.longitude))
            * 1000.0
    }
}

fn cities() -> impl Iterator<Item = (Point, &'static str)> {
    include_str!(env!("LOCUS_CITIES")).lines().map(|line| {
        let mut fields = line.split('\t');
        let lat = fields.next().unwrap().parse().expect("city latitude");
        let lon = fields.next().unwrap().parse().expect("city longitude");
        (Point::new(lat, lon), fields.next().expect("city timezone"))
    })
}

/// Compare local clocks over the coming year, including seasonal changes.
pub fn clock_offsets(zone: &str, now: i64) -> Result<Vec<i32>> {
    let path = Path::new(env!("LOCUS_ZONEINFO")).join(zone);
    let tz = tz::TimeZone::from_tz_data(
        &std::fs::read(&path).map_err(|e| format!("cannot read timezone {zone}: {e}"))?,
    )?;
    (0..366)
        .map(|day| Ok(tz.find_local_time_type(now + day * 86400)?.ut_offset()))
        .collect()
}

pub fn now() -> Result<i64> {
    Ok(SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs() as i64)
}

/// All replies constrain the maximum distance. Only the closest routes
/// contribute to the fit, as intercontinental detours can be very large.
fn fit(city: Point, observations: &[(Point, f64)]) -> Option<f64> {
    let mut residuals = [0.0; FIT_COUNT];
    for (index, &(anchor, ms)) in observations.iter().enumerate() {
        let km = city.distance(anchor);
        if km > ms * MAX_KM_PER_MS + METRO_SLACK_KM {
            return None;
        }
        if index < FIT_COUNT {
            residuals[index] = ms - km / TYPICAL_KM_PER_MS;
        }
    }

    // Subtract shared delay from Wi-Fi and the access network. A heavy-tailed
    // loss limits the influence of an unusually circuitous or congested route.
    let n = observations.len().min(FIT_COUNT);
    let mut sorted = residuals;
    sorted[..n].sort_unstable_by(f64::total_cmp);
    let baseline = ((sorted[(n - 1) / 2] + sorted[n / 2]) / 2.0).max(0.0);
    let fastest = observations[0].1;
    Some(
        residuals
            .iter()
            .zip(observations)
            .map(|(extra, (_, ms))| {
                let scale = 2.5 + 0.12 * (ms - fastest);
                ((extra - baseline) / scale).powi(2).ln_1p()
            })
            .sum(),
    )
}

pub fn estimate(readings: &[Reading]) -> Result<Report> {
    let n = readings.len();
    if n < 5 {
        return Ok(Report::skip(n, "Fewer than five landmarks responded"));
    }
    if readings
        .iter()
        .map(|r| r.remote)
        .collect::<HashSet<_>>()
        .len()
        != n
    {
        return Ok(Report::skip(
            n,
            "Different landmarks resolved to the same server",
        ));
    }
    let mut observations: Vec<_> = readings
        .iter()
        .map(|r| (Point::new(r.landmark.latitude, r.landmark.longitude), r.ms))
        .collect();
    observations.sort_unstable_by(|a, b| a.1.total_cmp(&b.1));
    if observations[0].1 > 40.0 || observations[2].1 > 100.0 {
        return Ok(Report::skip(n, "Too few low-latency landmarks"));
    }
    // Use each zone's best city. A vote per city would favour densely
    // catalogued places when the observations straddle a border.
    let mut scores = HashMap::new();
    let mut feasible = Vec::new();
    for (city, zone) in cities() {
        if let Some(loss) = fit(city, &observations) {
            feasible.push((city, loss));
            let best = scores.entry(zone).or_insert(loss);
            *best = best.min(loss);
        }
    }
    let mut ranked: Vec<_> = scores.into_iter().collect();
    ranked.sort_unstable_by(|a, b| a.1.total_cmp(&b.1).then(a.0.cmp(b.0)));
    let mut report = decide(n, &ranked)?;
    if report.timezone.is_some() {
        let (center, best) = feasible
            .iter()
            .copied()
            .min_by(|a, b| a.1.total_cmp(&b.1))
            .unwrap();
        // Report a regional radius, including competing locations within the
        // loss margin and slack for the approximate server coordinates.
        let radius = feasible
            .into_iter()
            .filter(|(_, score)| score - best < MIN_CLOCK_MARGIN)
            .map(|(point, _)| center.distance(point))
            .fold(0.0, f64::max);
        report.fix = Some(Fix {
            source: "latency",
            altitude: None,
            latitude: center.2.asin().to_degrees(),
            longitude: center.1.atan2(center.0).to_degrees(),
            accuracy: (radius + METRO_SLACK_KM).max(100.0) * 1000.0,
            timestamp: now()? as u64,
        });
    }
    Ok(report)
}

fn decide(n: usize, ranked: &[(&'static str, f64)]) -> Result<Report> {
    let Some(&(best, loss)) = ranked.first() else {
        return Ok(Report::skip(
            n,
            "No city satisfies the round-trip distance bounds",
        ));
    };
    let mut report = Report::skip(n, "The timing pattern fits no city well");
    report.candidates = ranked.iter().take(3).map(|&(zone, _)| zone).collect();
    if loss > MAX_MEAN_LOSS * n.min(FIT_COUNT) as f64 {
        return Ok(report);
    }
    let now = now()?;
    let offsets = clock_offsets(best, now)?;
    for &(zone, score) in &ranked[1..] {
        if score - loss >= MIN_CLOCK_MARGIN {
            break;
        }
        if clock_offsets(zone, now)? != offsets {
            report.reason = format!("Cannot distinguish {best} from {zone}");
            return Ok(report);
        }
    }
    report.status = Status::Estimated;
    report.timezone = Some(best.to_owned());
    report.reason = "Consistent timing and no close competing clock".into();
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::probe::landmarks;

    fn synthetic(lat: f64, lon: f64) -> Vec<Reading> {
        let here = Point::new(lat, lon);
        landmarks()
            .into_iter()
            .enumerate()
            .map(|(i, landmark)| Reading {
                landmark,
                ms: 6.0 + here.distance(Point::new(landmark.latitude, landmark.longitude)) / 70.0,
                remote: [192, 0, 2, i as u8].into(),
                local: [10, 0, 0, 1].into(),
            })
            .collect()
    }

    #[test]
    fn city_clock_data_is_complete() {
        let zones: HashSet<_> = cities().map(|(_, zone)| zone).collect();
        assert!(zones.len() > 300);
        for zone in zones {
            clock_offsets(zone, now().unwrap()).unwrap();
        }
    }

    #[test]
    fn great_circle_distances() {
        let across_date_line = Point::new(0.0, 179.0).distance(Point::new(0.0, -179.0));
        assert!((across_date_line - 222.4).abs() < 0.1);
        let antipodes = Point::new(0.0, 0.0).distance(Point::new(0.0, 180.0));
        assert!((antipodes - 20015.1).abs() < 0.1);
    }

    #[test]
    fn estimates_for_synthetic_trips() {
        for (lat, lon, expected) in [
            (37.77, -122.42, "America/Los_Angeles"),
            (39.74, -104.99, "America/Denver"),
            (32.78, -96.80, "America/Chicago"),
            (40.71, -74.01, "America/New_York"),
            (35.68, 139.69, "Asia/Tokyo"),
            (31.23, 121.47, "Asia/Shanghai"),
            (-33.87, 151.21, "Australia/Sydney"),
            (-23.55, -46.63, "America/Sao_Paulo"),
        ] {
            let report = estimate(&synthetic(lat, lon)).unwrap();
            assert_eq!(report.timezone.as_deref(), Some(expected), "{report:?}");
        }
    }

    #[test]
    fn uneven_delays_and_indirect_routes() {
        let delays = HashMap::from([
            ("San Francisco", 14),
            ("San Jose", 16),
            ("Los Angeles", 18),
            ("Hillsboro", 28),
            ("Las Vegas", 29),
            ("Vancouver", 33),
            ("Phoenix", 34),
            ("Seattle", 35),
            ("Denver", 36),
            ("Salt Lake City", 48),
            ("Calgary", 53),
            ("Chicago", 58),
            ("Tokyo", 122),
        ]);
        let mut readings = synthetic(0.0, 0.0);
        readings.retain_mut(|r| {
            let Some(ms) = delays.get(r.landmark.city) else {
                return false;
            };
            r.ms = f64::from(*ms);
            true
        });
        assert_eq!(
            estimate(&readings).unwrap().timezone.as_deref(),
            Some("America/Los_Angeles")
        );
    }

    #[test]
    fn rejects_sparse_slow_contradictory_and_intercepted_replies() {
        let mut readings = synthetic(35.68, 139.69);
        assert!(estimate(&[]).unwrap().timezone.is_none());
        assert!(estimate(&readings[..4]).unwrap().timezone.is_none());
        for delay in [150.0, 1.0] {
            for r in &mut readings {
                r.ms = delay;
            }
            assert!(estimate(&readings).unwrap().timezone.is_none());
        }
        let mut redirected = synthetic(35.68, 139.69);
        redirected[0].remote = redirected[1].remote;
        assert!(estimate(&redirected).unwrap().timezone.is_none());
    }

    #[test]
    fn clock_rules_matter_even_when_current_offsets_match() {
        let january_2026 = 1767225600;
        let colorado = clock_offsets("America/Denver", january_2026).unwrap();
        let arizona = clock_offsets("America/Phoenix", january_2026).unwrap();
        assert_eq!(colorado[0], arizona[0]);
        assert_ne!(colorado, arizona);
        let ambiguous = decide(10, &[("America/Denver", 1.0), ("America/Phoenix", 1.1)]).unwrap();
        assert_eq!(ambiguous.status, Status::Inconclusive);
        assert!(
            decide(10, &[("Asia/Tokyo", 13.0)])
                .unwrap()
                .timezone
                .is_none()
        );
    }
}
