mod estimate;
mod geoclue;
mod gps;
mod http;
mod probe;
mod radio;
mod sources;

use clap::Parser;
use serde::Serialize;
use std::process::ExitCode;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

#[derive(Parser)]
#[command(version, about)]
struct Options {
    /// Serve locations on the GeoClue2 system bus
    #[arg(long, conflicts_with_all = ["json", "verbose"])]
    geoclue: bool,

    /// Read a JSON list of sources. Latency always runs last (default: latency only)
    #[arg(long)]
    config: Option<std::path::PathBuf>,

    /// Print a machine-readable report
    #[arg(long)]
    json: bool,

    /// Show the ten fastest replies on stderr
    #[arg(short, long)]
    verbose: bool,
}

#[derive(Serialize, Debug, PartialEq)]
#[serde(rename_all = "lowercase")]
enum Status {
    Estimated,
    Inconclusive,
}

#[derive(Serialize, Debug)]
struct Report {
    #[serde(skip)]
    fix: Option<sources::Fix>,
    status: Status,
    timezone: Option<String>,
    reason: String,
    candidates: Vec<&'static str>,
    responses: usize,
}

impl Report {
    fn skip(responses: usize, reason: &str) -> Self {
        Self {
            fix: None,
            status: Status::Inconclusive,
            timezone: None,
            reason: reason.to_owned(),
            candidates: Vec::new(),
            responses,
        }
    }
}

fn latency(verbose: bool, guarded: bool) -> Result<Report> {
    let readings = probe::measure();
    if verbose {
        eprintln!("{} landmarks responded. Fastest replies:", readings.len());
        for r in readings.iter().take(10) {
            eprintln!("{:6.1} ms  {}  {}", r.ms, r.landmark.city, r.landmark.host);
        }
    }
    if guarded && !readings.is_empty() && !probe::physical_network(&readings)? {
        return Ok(Report::skip(
            readings.len(),
            "Virtual or unidentified network path",
        ));
    }
    estimate::estimate(&readings)
}

fn main() -> ExitCode {
    let options = Options::parse();
    let sources = sources::load(options.config.as_deref());
    if options.geoclue {
        return match sources.and_then(geoclue::serve) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("locus: {e}");
                ExitCode::FAILURE
            }
        };
    }
    match sources.and_then(|sources| sources::timezone(&sources, options.verbose)) {
        Ok(report) => {
            if options.json {
                println!("{}", serde_json::to_string(&report).unwrap());
            } else if let Some(zone) = &report.timezone {
                println!("{zone}");
            } else {
                eprintln!("locus: {}", report.reason);
            }
            if report.status == Status::Inconclusive {
                ExitCode::from(2)
            } else {
                ExitCode::SUCCESS
            }
        }
        Err(error) => {
            if options.json {
                println!(
                    "{}",
                    serde_json::json!({"status": "error", "reason": error.to_string()})
                );
            } else {
                eprintln!("locus: {error}");
            }
            ExitCode::FAILURE
        }
    }
}
