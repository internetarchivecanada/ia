use anyhow::Result;
use clap::Args;
use color_print::cstr;
use serde_json::{json, Map, Value};

use ia_core::speedtest::{
    Direction, DirectionReport, SpeedtestOpts, SpeedtestProgress, SpeedtestReport,
};
use ia_core::{IaClient, IaError};

use crate::output::SpeedtestDisplay;

#[derive(Args)]
#[command(
    about = "Measure download and upload speed to the Internet Archive",
    long_about = "Measure download and upload speed between this machine and the Internet \
        Archive's S3 endpoint, on one connection.\n\n\
        Download runs first, then upload, about 15 seconds each. Each direction starts with \
        a small request and sizes the next from the measured rate; the reported rate is \
        that of the largest completed request, in decimal megabytes and megabits per \
        second. A run moves at most 1 GB in all, half to each direction when both run; \
        this limit is fixed.\n\n\
        The two directions are timed as the browser version of the test times them. A \
        download is timed from the server's answer to its last byte. An upload is timed \
        from the start of the request to the server's answer, so it includes opening the \
        connection, which every request does; on the largest request this is a small share \
        of the time.\n\n\
        The download number is one connection to the S3 host. `ia-cli download` uses several \
        connections per file, so it can be faster than this number.\n\n\
        Exits 1 if a direction that was asked for produced no rate.",
    after_long_help = cstr!(
        "<bold><underline>Examples:</underline></bold>\n\
         \n  <dim># Measure download and upload speed</dim>\n  <bold>$ ia-cli speedtest</bold>\n\
         \n  <dim># Measure upload speed only</dim>\n  <bold>$ ia-cli speedtest --no-download</bold>\n\
         \n  <dim># Machine-readable result, every request included</dim>\n  <bold>$ ia-cli speedtest --json</bold>\n"
    ),
)]
pub struct SpeedtestArgs {
    /// Skip the download test (for example on a metered downlink)
    #[arg(long, conflicts_with = "no_upload")]
    pub no_download: bool,

    /// Skip the upload test (for example on a metered or slow uplink)
    #[arg(long)]
    pub no_upload: bool,

    /// Output results as JSON
    #[arg(long)]
    pub json: bool,
}

pub async fn run(client: &IaClient, args: SpeedtestArgs, quiet: u8) -> Result<()> {
    let opts = if args.no_download {
        SpeedtestOpts::only(Direction::Upload)
    } else if args.no_upload {
        SpeedtestOpts::only(Direction::Download)
    } else {
        SpeedtestOpts::both()
    };

    // As for `ia download` and `ia upload`: no bar with `--json` or `-q`,
    // and indicatif draws none when stderr is not a terminal.
    let display = (!args.json && quiet == 0).then(SpeedtestDisplay::new);
    let progress = |p: SpeedtestProgress| {
        if let Some(d) = &display {
            d.update(p.direction, p.bytes, p.requested);
        }
    };
    // Ctrl-C ends the run; if the handler cannot be installed, the run
    // simply cannot be interrupted this way.
    let cancel = async {
        if tokio::signal::ctrl_c().await.is_err() {
            std::future::pending::<()>().await;
        }
    };

    let result = ia_core::speedtest::speedtest(client, opts, progress, cancel).await;
    if let Some(d) = &display {
        d.finish();
    }
    let report = match result {
        Ok(report) => report,
        Err(e) => {
            if args.json {
                ia_core::write_json_error(&e);
                std::process::exit(1);
            }
            return Err(e.into());
        }
    };
    if args.json {
        println!("{}", serde_json::to_string_pretty(&report_json(&report))?);
        for err in direction_errors(&report) {
            ia_core::write_json_error(err);
        }
        if report.interrupted {
            ia_core::write_json_error(&IaError::Interrupted);
        }
    } else {
        print!("{}", report_text(&report));
        if report.interrupted {
            eprintln!("interrupted");
        }
    }

    if !report.succeeded() {
        std::process::exit(1);
    }
    Ok(())
}

fn direction_errors(report: &SpeedtestReport) -> impl Iterator<Item = &IaError> {
    [&report.download, &report.upload]
        .into_iter()
        .flatten()
        .filter_map(|d| d.error.as_ref())
}

/// The result for a person: one line per direction.
fn report_text(report: &SpeedtestReport) -> String {
    let mut out = format!("Server:    {}\n", report.host);
    for (label, dir) in [
        ("Download:  ", &report.download),
        ("Upload:    ", &report.upload),
    ] {
        let Some(dir) = dir else { continue };
        out.push_str(label);
        out.push_str(&direction_text(dir));
        out.push('\n');
    }
    out
}

fn direction_text(dir: &DirectionReport) -> String {
    if let Some(err) = &dir.error {
        return format!("failed: {err}");
    }
    let Some(rate) = &dir.rate else {
        return "no result".to_string();
    };
    let connections = "one connection";
    let mut line = format!(
        "{:.2} MB/s ({:.1} Mbit/s), {} bytes in {:.2} s, {connections}",
        rate.bytes_per_second / 1e6,
        rate.bytes_per_second * 8.0 / 1e6,
        group_digits(rate.bytes),
        rate.seconds,
    );
    if rate.cut_off {
        line.push_str(&format!(
            ", cut off at {} s",
            ia_core::speedtest::DEADLINE.as_secs()
        ));
    }
    line
}

/// 183500000 → "183,500,000".
fn group_digits(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// The `--json` result. Field names are shared with the Python tool.
fn report_json(report: &SpeedtestReport) -> Value {
    let mut v = json!({
        "host": report.host,
        "connections": report.connections,
        "interrupted": report.interrupted,
        "total_bytes": report.total_bytes,
    });
    if let Value::Object(m) = &mut v {
        if let Some(d) = &report.download {
            m.insert("download".into(), direction_json(d));
        }
        if let Some(d) = &report.upload {
            m.insert("upload".into(), direction_json(d));
        }
    }
    v
}

fn direction_json(dir: &DirectionReport) -> Value {
    let mut m = Map::new();
    if let Some(rate) = &dir.rate {
        m.insert("bytes_per_second".into(), json!(rate.bytes_per_second));
        m.insert("bytes".into(), json!(rate.bytes));
        m.insert("seconds".into(), json!(rate.seconds));
        m.insert("cut_off".into(), json!(rate.cut_off));
        if let Some(b) = rate.server_bytes {
            m.insert("server_bytes".into(), json!(b));
        }
        if let Some(s) = rate.server_seconds {
            m.insert("server_seconds".into(), json!(s));
        }
    }
    if let Some(err) = &dir.error {
        m.insert("error".into(), json!(err.to_json_error().error));
    }
    m.insert("total_bytes".into(), json!(dir.total_bytes));
    let requests: Vec<Value> = dir
        .requests
        .iter()
        .map(|r| {
            let mut s = json!({
                "requested": r.requested,
                "bytes": r.bytes,
                "seconds": r.seconds,
                "outcome": r.outcome.as_str(),
            });
            if let Value::Object(o) = &mut s {
                if let Some(b) = r.server_bytes {
                    o.insert("server_bytes".into(), json!(b));
                }
                if let Some(t) = r.server_seconds {
                    o.insert("server_seconds".into(), json!(t));
                }
            }
            s
        })
        .collect();
    m.insert("requests".into(), Value::Array(requests));
    Value::Object(m)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn help_examples_parse() {
        let mut cmd = crate::command();
        cmd.build();
        let help = cmd
            .find_subcommand_mut("speedtest")
            .unwrap()
            .render_long_help()
            .to_string();
        let examples: Vec<&str> = help
            .lines()
            .filter_map(|l| l.trim().strip_prefix("$ "))
            .collect();
        assert_eq!(examples.len(), 3, "{help}");
        for line in examples {
            let argv: Vec<&str> = line.split_whitespace().collect();
            crate::command()
                .try_get_matches_from(&argv)
                .unwrap_or_else(|e| panic!("{line}: {e}"));
        }
    }

    #[test]
    fn digits_are_grouped_in_threes() {
        assert_eq!(group_digits(0), "0");
        assert_eq!(group_digits(999), "999");
        assert_eq!(group_digits(1_000), "1,000");
        assert_eq!(group_digits(183_500_000), "183,500,000");
    }
}
