//! Try configured providers in order, reserving network timing for last.
pub use crate::http::post;
use crate::{Report, Result, Status, estimate, gps, http, radio};
use serde::Deserialize;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy)]
pub struct Fix {
    pub latitude: f64,
    pub longitude: f64,
    pub accuracy: f64,
    pub altitude: Option<f64>,
    pub timestamp: u64,
    pub source: &'static str,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase", deny_unknown_fields)]
pub enum Source {
    Static { path: PathBuf },
    Gpsd { address: String },
    Nmea { address: String },
    Wifi { url: String },
    Cellular { url: String },
    Geoip { url: String },
    Latency,
}

pub fn load(path: Option<&Path>) -> Result<Vec<Source>> {
    let Some(path) = path else {
        return Ok(vec![Source::Latency]);
    };
    let sources: Vec<Source> = serde_json::from_slice(&std::fs::read(path)?)?;
    if sources.is_empty() {
        return Err("empty source list".into());
    }
    Ok(sources)
}

enum Request {
    Location,
    Timezone,
}

pub fn locate(sources: &[Source]) -> Result<Report> {
    select(sources, Request::Location, false, || {
        crate::latency(false, true)
    })
}

pub fn timezone(sources: &[Source], verbose: bool) -> Result<Report> {
    select(sources, Request::Timezone, verbose, || {
        crate::latency(verbose, false)
    })
}

fn select(
    sources: &[Source],
    request: Request,
    verbose: bool,
    latency: impl FnOnce() -> Result<Report>,
) -> Result<Report> {
    let mut last = Report::skip(0, "No location provider returned a fix");
    let mut allow_latency = false;
    for source in sources {
        let result = match source {
            Source::Static { path } => gps::static_file(path),
            Source::Gpsd { address } => gps::gpsd(address),
            Source::Nmea { address } => gps::nmea(address),
            Source::Wifi { url } => radio::wifi(url),
            Source::Cellular { url } => radio::cellular(url),
            Source::Geoip { url } => http::geoip(url),
            Source::Latency => {
                allow_latency = true;
                continue;
            }
        };
        match result {
            Ok(fix) if fix.valid() => {
                // GeoClue can use a fix even when its uncertainty spans two clocks.
                let timezone = match request {
                    Request::Location => None,
                    Request::Timezone => fix.timezone()?,
                };
                if matches!(request, Request::Location) || timezone.is_some() {
                    return Ok(Report {
                        fix: Some(fix),
                        reason: format!("Location from {}", fix.source),
                        status: Status::Estimated,
                        timezone,
                        candidates: Vec::new(),
                        responses: 0,
                    });
                }
                last = Report::skip(0, "Location uncertainty crosses a timezone boundary");
            }
            Ok(_) => last = Report::skip(0, "Invalid location values"),
            Err(e) => last = Report::skip(0, &e.to_string()),
        }
        if verbose {
            eprintln!("locus: {}", last.reason);
        }
    }
    if allow_latency { latency() } else { Ok(last) }
}

impl Fix {
    pub(crate) fn valid(self) -> bool {
        self.latitude.abs() <= 90.0
            && self.longitude.abs() <= 180.0
            && (0.0..=20_040_000.0).contains(&self.accuracy)
            && self.altitude.is_none_or(f64::is_finite)
    }

    /// Sample the uncertainty circle as well as the centre. Pass coordinates on
    /// stdin so that they aren't visible in the process list.
    fn timezone(self) -> Result<Option<String>> {
        use std::io::Write;
        use std::process::{Command, Stdio};
        let mut child = Command::new("tzf")
            .args(["--stdin-order", "lat-lng"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        let mut input = child.stdin.take().unwrap();
        writeln!(input, "{},{}", self.latitude, self.longitude)?;
        let (lat, lon) = (self.latitude.to_radians(), self.longitude.to_radians());
        let angle = self.accuracy / 6_371_000.0;
        for i in 0..8 {
            let bearing = i as f64 * std::f64::consts::FRAC_PI_4;
            let y = (lat.sin() * angle.cos() + lat.cos() * angle.sin() * bearing.cos())
                .clamp(-1., 1.)
                .asin();
            let x = lon
                + (bearing.sin() * angle.sin() * lat.cos())
                    .atan2(angle.cos() - lat.sin() * y.sin());
            writeln!(
                input,
                "{},{}",
                y.to_degrees(),
                (x.to_degrees() + 180.0).rem_euclid(360.0) - 180.0
            )?;
        }
        drop(input);
        let output = child.wait_with_output()?;
        if !output.status.success() {
            return Err("tzf failed to resolve timezone boundaries".into());
        }
        let lines = String::from_utf8(output.stdout)?;
        let zones = lines
            .lines()
            .map(serde_json::from_str::<String>)
            .collect::<std::result::Result<Vec<_>, _>>()?;
        if zones.len() != 9 || zones[0].is_empty() || zones[0].starts_with("Etc/") {
            return Ok(None);
        }
        let now = estimate::now()?;
        let clock = estimate::clock_offsets(&zones[0], now)?;
        for zone in &zones[1..] {
            if zone != &zones[0]
                && (zone.is_empty()
                    || zone.starts_with("Etc/")
                    || estimate::clock_offsets(zone, now)? != clock)
            {
                return Ok(None);
            }
        }
        Ok(Some(zones[0].clone()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(path: &str) -> Source {
        Source::Static { path: path.into() }
    }

    fn unexpected_latency() -> Result<Report> {
        panic!("network timing should not run")
    }

    #[test]
    fn earlier_latency_entries_never_preempt_a_usable_source() {
        let sources = [
            Source::Latency,
            file("tests/missing"),
            Source::Latency,
            file("tests/geolocation"),
        ];
        let location = select(&sources, Request::Location, false, unexpected_latency).unwrap();
        assert_eq!(location.fix.unwrap().source, "static");
        let zone = select(&sources, Request::Timezone, false, unexpected_latency).unwrap();
        assert_eq!(zone.timezone.as_deref(), Some("Asia/Tokyo"));
    }

    #[test]
    fn timing_requires_an_entry_and_runs_once_after_failures() {
        for request in [Request::Location, Request::Timezone] {
            let offline =
                select(&[file("tests/missing")], request, false, unexpected_latency).unwrap();
            assert_eq!(offline.status, Status::Inconclusive);
        }
        for request in [Request::Location, Request::Timezone] {
            let sources = [Source::Latency, file("tests/missing"), Source::Latency];
            let report = select(&sources, request, false, || {
                Ok(Report::skip(3, "probe result"))
            })
            .unwrap();
            assert_eq!(report.responses, 3);
        }
    }

    #[test]
    fn ambiguous_fix_is_useful_for_location_but_timezone_keeps_searching() {
        let sources = [
            Source::Latency,
            file("tests/border-geolocation"),
            file("tests/geolocation"),
        ];
        let location = select(&sources, Request::Location, false, unexpected_latency).unwrap();
        assert_eq!(location.fix.unwrap().latitude, 41.88);
        let zone = select(&sources, Request::Timezone, false, unexpected_latency).unwrap();
        assert_eq!(zone.timezone.as_deref(), Some("Asia/Tokyo"));
        let fallback = select(&sources[..2], Request::Timezone, false, || {
            Ok(Report::skip(3, "probe result"))
        })
        .unwrap();
        assert_eq!(fallback.responses, 3);
    }
}
