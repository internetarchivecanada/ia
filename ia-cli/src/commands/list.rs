use anyhow::{bail, Context, Result};
use clap::Args;
use color_print::cstr;
use comfy_table::{Cell, Color, Table};
use console::style;

use ia_core::files::{self, FileFilter};
use ia_core::types::FileSource;
use ia_core::IaClient;

#[derive(Args)]
#[command(
    about = "List files in an item with filtering and formatting",
    long_about = "List files in an Internet Archive item. Displays a table of files with name, \
        size, and format by default. Use --columns to customize output, --glob to filter, or \
        --all for full file metadata as JSON.",
    after_long_help = cstr!(
        "<bold><underline>Examples:</underline></bold>\n\
         \n  <dim># List files in an item</dim>\n  <bold>$ ia-cli list nasa</bold>\
         \n\n  <dim># Show only original files with download URLs</dim>\n  <bold>$ ia-cli list nasa --source original --location</bold>\
         \n\n  <dim># Output file list as JSON (for scripts/agents)</dim>\n  <bold>$ ia-cli list nasa --json</bold>\
         \n\n  <dim># Choose the columns, with a header line</dim>\n  <bold>$ ia-cli list nasa --columns name,size,md5 --headers</bold>\
         \n\n  <dim># Only files matching a glob</dim>\n  <bold>$ ia-cli list nasa --glob \"*.pdf\"</bold>\n"
    ),
)]
pub struct ListArgs {
    /// Item identifier
    pub identifier: String,

    /// Columns to show (comma-separated: name,size,format,source,md5,mtime)
    #[arg(long)]
    pub columns: Option<String>,

    /// Filter files by glob pattern
    #[arg(short = 'g', long)]
    pub glob: Option<String>,

    /// Print full download URLs
    #[arg(long)]
    pub location: bool,

    /// Show all file metadata as JSON
    #[arg(short = 'a', long)]
    pub all: bool,

    /// Print column headers
    #[arg(short = 'V', long = "headers")]
    pub headers: bool,

    /// Output results as JSON (one object per line)
    #[arg(long)]
    pub json: bool,

    /// Filter by source type (original, derivative, metadata)
    #[arg(long, value_parser = parse_source)]
    pub source: Option<FileSource>,
}

fn parse_source(s: &str) -> std::result::Result<FileSource, String> {
    match s.to_lowercase().as_str() {
        "original" => Ok(FileSource::Original),
        "derivative" => Ok(FileSource::Derivative),
        "metadata" => Ok(FileSource::Metadata),
        _ => Err(format!("unknown source: {s}")),
    }
}

pub async fn run(client: &IaClient, args: ListArgs, quiet: u8) -> Result<()> {
    let item = client
        .get_item(&args.identifier)
        .await
        .context(format!("failed to fetch metadata for {}", args.identifier))?;

    let filter = FileFilter {
        glob: args.glob,
        source: args.source,
        ..Default::default()
    };

    if let Err(msg) = ia_core::files::validate_filter(&filter) {
        bail!("{msg}");
    }

    let file_list = files::list(&item, &filter);

    if file_list.is_empty() {
        if !args.json && quiet < 2 {
            eprintln!("no files match filters");
        }
        return Ok(());
    }

    // --json: JSONL output (one file object per line)
    if args.json {
        for f in &file_list {
            println!("{}", serde_json::to_string(f).unwrap_or_default());
        }
        return Ok(());
    }

    // --all: print full JSON for each file
    if args.all {
        for f in &file_list {
            println!("{}", serde_json::to_string_pretty(f)?);
        }
        return Ok(());
    }

    // --location: print download URLs
    if args.location {
        for f in &file_list {
            let encoded = urlencoding::encode(&f.name);
            println!(
                "{}/download/{}/{}",
                client.url(""),
                args.identifier,
                encoded
            );
        }
        return Ok(());
    }

    // Determine which columns to show
    let default_cols = vec!["name", "size", "format", "source"];
    let columns: Vec<&str> = if let Some(ref cols) = args.columns {
        cols.split(',').map(|c| c.trim()).collect()
    } else {
        default_cols
    };

    // Table output
    let mut table = Table::new();
    table.load_style(comfy_table::presets::NOTHING);

    if args.headers {
        let headers: Vec<Cell> = columns
            .iter()
            .map(|c| Cell::new(c.to_uppercase()).fg(Color::Cyan))
            .collect();
        table.set_header(headers);
    }

    for f in &file_list {
        let row: Vec<String> = columns
            .iter()
            .map(|col| match *col {
                "name" => f.name.clone(),
                "size" => f.size.map(crate::output::format_bytes).unwrap_or_default(),
                "format" => f.format.clone().unwrap_or_default(),
                "source" => f.source.clone().unwrap_or_default(),
                "md5" => f.md5.clone().unwrap_or_default(),
                "mtime" => f
                    .mtime
                    .map(|t| {
                        chrono::DateTime::from_timestamp(t as i64, 0)
                            .map(|d| d.format("%Y-%m-%d %H:%M").to_string())
                            .unwrap_or_else(|| t.to_string())
                    })
                    .unwrap_or_default(),
                "sha1" => f.sha1.clone().unwrap_or_default(),
                other => f
                    .extra
                    .get(other)
                    .map(|v| v.to_string())
                    .unwrap_or_default(),
            })
            .collect();
        table.add_row(row);
    }

    println!("{table}");

    // Summary
    if quiet == 0 {
        let total = files::total_size(&file_list);
        eprintln!(
            "\n{}  {} files ({})",
            style(&args.identifier).bold(),
            file_list.len(),
            crate::output::format_bytes(total),
        );
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn json_file_output_shape() {
        let f = ia_core::types::FileMetadata {
            name: "photo.jpg".to_string(),
            size: Some(4200000),
            format: Some("JPEG".to_string()),
            source: Some("original".to_string()),
            md5: Some("abc123".to_string()),
            sha1: None,
            crc32: None,
            mtime: None,
            original: None,
            rotation: None,
            extra: Default::default(),
        };
        let v: serde_json::Value = serde_json::to_value(&f).unwrap();
        assert_eq!(v["name"], "photo.jpg");
        assert_eq!(v["size"], 4200000);
        assert_eq!(v["format"], "JPEG");
        assert_eq!(v["source"], "original");
        assert_eq!(v["md5"], "abc123");
    }

    #[test]
    fn json_file_output_is_compact() {
        let f = ia_core::types::FileMetadata {
            name: "test.txt".to_string(),
            size: Some(100),
            format: None,
            source: None,
            md5: None,
            sha1: None,
            crc32: None,
            mtime: None,
            original: None,
            rotation: None,
            extra: Default::default(),
        };
        let s = serde_json::to_string(&f).unwrap();
        // Must be compact (single line, no pretty printing)
        assert!(!s.contains('\n'));
        // Must be valid JSON
        let _: serde_json::Value = serde_json::from_str(&s).unwrap();
    }
}
