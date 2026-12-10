use std::io::IsTerminal;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{bail, Context, Result};
use clap::{Args, Subcommand};
use color_print::cstr;
use console::style;

use ia_core::joblog::{JoblogEntry, JoblogWriter};
use ia_core::spreadsheet::{read_spreadsheet_rows, NumberedRecord};
use ia_core::upload::batch::{
    check_batch_collections, group_records_with_rows, set_aside_uploaded, upload_groups,
    validate_batch, ItemGroup,
};
use ia_core::upload::template::{REMOTE_NAME_COLUMN, TEMPLATE_COLUMNS};
use ia_core::upload::{
    generate_template, upload_item, write_template_csv, Multipart, TemplateOpts, UploadOpts,
    UploadProgress, UploadResult, UploadStatus,
};
use ia_core::IaClient;

/// Set of (item, file) pairs for auto-resume skip checking.
type SkipSet = std::collections::HashSet<(String, String)>;

/// Callback invoked after each file result is produced (for streaming joblog writes).
type OnResultCallback = Arc<dyn Fn(&UploadResult) + Send + Sync>;

/// Build the auto-resume skip set from an existing joblog.
fn build_skip_set(
    joblog_path: &Option<PathBuf>,
    no_resume: bool,
    quiet: u8,
) -> Result<Option<Arc<SkipSet>>> {
    if no_resume {
        return Ok(None);
    }
    let path = match joblog_path {
        Some(p) if p.exists() => p,
        _ => return Ok(None),
    };
    let entries = ia_core::joblog::read(path).context(format!(
        "failed to read joblog for resume: {}",
        path.display()
    ))?;
    let set = ia_core::joblog::successful_files(&entries, "upload");
    if set.is_empty() {
        return Ok(None);
    }
    if quiet == 0 {
        eprintln!(
            "{} Resuming: {} files already uploaded (from {})",
            style("▸").cyan(),
            set.len(),
            path.display(),
        );
    }
    Ok(Some(Arc::new(set)))
}

// ─── CLI args ────────────────────────────────────────────────────────────────

#[derive(Debug, Args)]
#[command(
    about = "Upload files to the Internet Archive",
    long_about = "Upload files to the Internet Archive. Uploads one or more files to a single item, \
        with options for metadata, checksum verification, directory structure, and retry logic. Supports batch \
        uploads from spreadsheets and template generation for bulk workflows.\n\n\
        Each file is sent either in one PUT or as a multipart upload in 100 MiB parts, chosen before its \
        first attempt from --multipart and the file's size alone. By default (--multipart=auto) a file \
        larger than 100 MiB is a multipart upload and a file of 100 MiB or less is a single PUT; \
        --multipart=SIZE moves that cutoff, --multipart (--multipart=on) makes every file multipart, and \
        --no-multipart (--multipart=off) makes every file a single PUT. A single PUT that dies is retried \
        as a single PUT; nothing switches to multipart on failure. If an upload is interrupted (the process \
        is killed, the network drops past the retries), a single-PUT file is sent again from byte 0 on the \
        rerun, and a multipart file resumes from the parts already on IA after checking them against the \
        local file; either way, a file the item already lists with the same md5 is skipped. --joblog adds a \
        layer on top of both: files a previous run finished are skipped without a request.\n\n\
        An option given before a subcommand name is used there when the subcommand takes it \
        with the same meaning (--json before template or cleanup, --dry-run before cleanup); \
        anything else given before the name is refused before any request.",
    after_long_help = cstr!(
        "<bold><underline>Examples:</underline></bold>\n\
         \n  <dim># Upload a file to an existing or new item</dim>\
         \n  <bold>$ ia-cli upload my-item file.pdf -m mediatype:texts -m collection:opensource</bold>\
         \n\n  <dim># Upload a directory, preserving structure</dim>\
         \n  <bold>$ ia-cli upload my-item ./scans/ --keep-directories</bold>\
         \n\n  <dim># Upload from stdin with an explicit remote name</dim>\
         \n  <bold>$ cat data.csv | ia-cli upload my-item - --remote-name data.csv</bold>\
         \n\n  <dim># Batch upload from a spreadsheet</dim>\
         \n  <bold>$ ia-cli upload --spreadsheet batch.csv</bold>\
         \n\n  <dim># Generate a template spreadsheet from a directory</dim>\
         \n  <bold>$ ia-cli upload template ./files/ -o template.csv</bold>\
         \n\n  <dim># Dry run — validate without uploading</dim>\
         \n  <bold>$ ia-cli upload my-item file.pdf --dry-run</bold>\
         \n\n  <dim># Upload without generating derivatives</dim>\
         \n  <bold>$ ia-cli upload my-item ./files/ --no-derive</bold>\
         \n\n  <dim># Put the files under a folder in the item</dim>\
         \n  <bold>$ ia-cli upload my-item ./files/ --remote-dir scans/2026</bold>\
         \n\n  <dim># Try an upload in the test collection (removed after 30 days)</dim>\
         \n  <bold>$ ia-cli upload my-item file.pdf --test-item</bold>\
         \n\n  <dim># Skip the files a previous run finished: rerun with the same --joblog</dim>\
         \n  <bold>$ ia-cli upload --spreadsheet batch.csv --joblog upload.jsonl</bold>\
         \n\n  <dim># Force re-upload everything (ignore remote MD5)</dim>\
         \n  <bold>$ ia-cli upload --spreadsheet batch.csv --clobber</bold>\
         \n\n  <dim># Force re-upload ignoring joblog</dim>\
         \n  <bold>$ ia-cli upload --spreadsheet batch.csv --joblog upload.jsonl --no-resume</bold>\
         \n\n  <dim># More files will follow later: send the item's expected final size, in bytes</dim>\
         \n  <bold>$ ia-cli upload my-item part-001.mp4 --size-hint \"$FINAL_SIZE_BYTES\"</bold>\
         \n\n  <dim># Default: files over 100 MiB as multipart, the rest as single PUTs</dim>\
         \n  <bold>$ ia-cli upload my-item ./files/</bold>\
         \n\n  <dim># Multipart only for files over 500 MiB</dim>\
         \n  <bold>$ ia-cli upload my-item ./files/ --multipart=500M</bold>\
         \n\n  <dim># See which files would be multipart, without uploading</dim>\
         \n  <bold>$ ia-cli upload my-item ./files/ --multipart=500M --dry-run</bold>\
         \n\n  <dim># Every file as multipart (same as --multipart=on)</dim>\
         \n  <bold>$ ia-cli upload my-item big.iso --multipart</bold>\
         \n\n  <dim># Every file a single PUT, never multipart (same as --multipart=off)</dim>\
         \n  <bold>$ ia-cli upload my-item ./segments/ --no-multipart</bold>\
         \n\n  <dim># Ride out a flaky link: 20 retries per part</dim>\
         \n  <bold>$ ia-cli upload my-item big.iso --multipart --retries 20</bold>\
         \n\n  <dim># A part failed for good? The upload is kept on IA: rerun to resume from</dim>\
         \n  <dim># the parts already there (checked against the file first), or discard it</dim>\
         \n  <bold>$ ia-cli upload my-item big.iso --multipart</bold>\
         \n  <bold>$ ia-cli upload cleanup my-item big.iso --abort</bold>\n"
    ),
    subcommand_required = false,
)]
pub struct UploadArgs {
    /// Batch upload from a spreadsheet (CSV/TSV/XLSX/ODS/JSONL)
    #[arg(long, conflicts_with_all = ["identifier", "files"])]
    pub spreadsheet: Option<PathBuf>,

    /// Item identifier
    #[arg()]
    pub identifier: Option<String>,

    /// Files or directories to upload
    #[arg()]
    pub files: Vec<PathBuf>,

    /// Set metadata field (repeatable, KEY:VALUE)
    #[arg(short = 'm', long = "metadata")]
    pub metadata: Vec<String>,

    /// Additional HTTP header (repeatable, KEY:VALUE)
    #[arg(long = "header")]
    pub header: Vec<String>,

    /// Explicit remote filename (required for stdin)
    #[arg(long)]
    pub remote_name: Option<String>,

    /// Prepend path prefix to all remote filenames (leading and trailing `/` are ignored)
    #[arg(long)]
    pub remote_dir: Option<String>,

    /// Keep the directory structure in remote filenames
    ///
    /// A relative path below the current directory is kept as given, without
    /// `./` (`scans/sub/a.pdf`). An absolute path, or one starting with `..`,
    /// keeps only its last name (directory or file) and what is below it
    /// (`../scans` and `/data/scans` both give `scans/sub/a.pdf`;
    /// `/data/a.pdf` gives `a.pdf`). A path with no last name (`..`, `/`)
    /// keeps only what is below it. Two files that would get the same name,
    /// or a name that would leave the item, are refused before anything is
    /// sent.
    #[arg(long)]
    pub keep_directories: bool,

    /// Skip derivative generation
    #[arg(long)]
    pub no_derive: bool,

    /// Don't keep old file versions
    #[arg(long)]
    pub no_backup: bool,

    /// Error if item doesn't already exist
    #[arg(long)]
    pub no_auto_make_bucket: bool,

    /// Skip the Content-MD5 header (on a single PUT, and on each part of a multipart upload)
    #[arg(long)]
    pub no_verify: bool,

    /// Don't send x-archive-size-hint
    #[arg(long)]
    pub no_size_hint: bool,

    /// Send this x-archive-size-hint (whole bytes) instead of the files' total size
    ///
    /// Without it, the first file that uploads carries the total size of all
    /// the item's files as x-archive-size-hint, which IA uses to place a new
    /// item. --size-hint sends the given number of bytes there instead,
    /// exactly as given. Refused with --no-size-hint and with a --header
    /// that sets x-archive-size-hint.
    #[arg(long, value_name = "BYTES", conflicts_with = "no_size_hint")]
    pub size_hint: Option<u64>,

    /// Skip collection existence check
    #[arg(long)]
    pub no_collection_check: bool,

    /// Path to pre-computed MD5 checksums file
    #[arg(long = "checksum-file", alias = "checksums")]
    pub checksum_file: Option<PathBuf>,

    /// Force re-upload even when remote file has matching MD5 (with --no-verify too, no md5 is computed at all)
    #[arg(long)]
    pub clobber: bool,

    /// Delete the local file once IA has accepted the upload with its md5 (refused with --no-verify); a --spreadsheet rerun with the same --joblog does not need the deleted files
    #[arg(long)]
    pub delete_after_upload: bool,

    /// Upload to test_collection (auto-removed after 30 days)
    #[arg(long)]
    pub test_item: bool,

    /// Open item in browser after upload
    #[arg(long)]
    pub open_after_upload: bool,

    /// Validate everything, upload nothing; list each file and whether it would be multipart (not in --json output)
    #[arg(long)]
    pub dry_run: bool,

    /// Retry attempts per IA-S3 request (per part of a multipart upload); a send
    /// dead for 60 s, or no answer within 120 s after the request was sent, spends one
    ///
    /// Waits between attempts are random, up to a cap that doubles from 1 s
    /// to 60 s. A Retry-After header from the server sets the wait instead,
    /// as given, even above 60 s; Retry-After: 0 means re-send at once. A
    /// dead send or an unanswered body is re-sent at once.
    #[arg(long, default_value = "10")]
    pub retries: u32,

    /// Output results as JSONL
    #[arg(long)]
    pub json: bool,

    /// When a file is sent as multipart: auto (over 100 MiB, the default), on, off, or over SIZE
    ///
    /// auto: a file larger than 100 MiB (104857600 bytes) is a multipart
    /// upload from its first attempt; a file of that size or less is a
    /// single PUT. SIZE: the same, with SIZE as the cutoff: a whole number
    /// of bytes, or a whole number followed by K, M or G (either case) for
    /// powers of 1024 (--multipart=500M sends files larger than 500 MiB as
    /// multipart); 0 is refused. on, or --multipart with no value: every
    /// file is a multipart upload. off: every file is a single PUT, as with
    /// --no-multipart. auto, on and off are lower case. A value must be
    /// attached with '=' (--multipart=500M): in '--multipart 500M' the flag
    /// has no value and 500M is the next argument. --dry-run shows which
    /// files would be multipart. Refused with --no-multipart.
    ///
    /// The path is chosen from this setting and the file's size alone. A
    /// single PUT that dies on the way is retried as a single PUT; nothing
    /// switches to multipart on failure. A file a single PUT is chosen for
    /// is sent that way even when IA holds an unfinished multipart upload
    /// of it, for example one left by an older ia-cli; 'ia-cli upload cleanup
    /// ITEM' lists such uploads.
    ///
    /// A multipart upload is sent in 100 MiB parts, each retried on its own.
    /// Before sending any part it lists the item's unfinished multipart
    /// uploads (one listing per multipart file, more than one request if IA
    /// pages it) and looks for ones of the same file name; if that listing
    /// fails for good, the file fails. A part that fails for good (IA refuses it, or
    /// its --retries run out) does not abort the upload: the parts IA
    /// already holds stay there, the error names its upload ID, and
    /// rerunning the same command resumes from the parts already on IA.
    /// 'ia-cli upload cleanup ITEM FILE --abort' discards a kept upload instead;
    /// one left alone may be cleaned up by IA after 30 days or more. A rerun
    /// resumes only when every part IA holds matches the local file by size
    /// and md5; otherwise a fresh upload starts and the stale one is left
    /// for cleanup, named in a warning.
    ///
    /// A file the item already has is skipped, as with a single PUT
    /// (--clobber uploads it anyway). Each part's md5 goes to IA with the
    /// completion request, and IA checks every part against it before
    /// accepting; an accepted completion is the upload.
    #[arg(
        long,
        value_name = "auto|on|off|SIZE",
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "on",
        value_parser = parse_multipart
    )]
    pub multipart: Option<Multipart>,

    /// Send every file as a single PUT, retried as a single PUT (same as --multipart=off)
    ///
    /// No multipart request of any kind is sent. A file with an unfinished
    /// multipart upload on IA from an earlier run is sent as a single PUT;
    /// the run does not list, resume or abort that upload ('ia-cli upload
    /// cleanup ITEM' lists it, 'ia-cli upload cleanup ITEM FILE --abort' aborts
    /// it). Refused with --multipart in any form.
    #[arg(long, conflicts_with = "multipart")]
    pub no_multipart: bool,

    /// Full-screen TUI dashboard for monitoring upload progress
    #[arg(long)]
    pub dashboard: bool,

    #[command(subcommand)]
    pub command: Option<UploadCommand>,
}

#[derive(Debug, Subcommand)]
pub enum UploadCommand {
    /// Batch upload from a spreadsheet (deprecated: use --spreadsheet)
    #[command(hide = true)]
    Import(ImportArgs),

    /// Generate a template spreadsheet from a directory
    #[command(
        long_about = "Scan a directory and generate a template spreadsheet with one row per file. \
            The template includes columns for identifier, file, mediatype, collection, title, \
            and other common metadata fields. Fill in the template and use 'ia-cli upload --spreadsheet' \
            to perform the batch upload. With -o, the file's extension (.csv, .tsv or .xlsx) \
            sets the format; running it again replaces the file.",
        after_long_help = cstr!(
            "<bold><underline>Examples:</underline></bold>\n\
             \n  <dim># Generate CSV template to stdout</dim>\
             \n  <bold>$ ia-cli upload template ./files/</bold>\
             \n\n  <dim># Generate template to file with auto-identifiers from filenames</dim>\
             \n  <bold>$ ia-cli upload template ./files/ -o template.csv --identifier-from-filename</bold>\
             \n\n  <dim># Generate template with identifier prefix</dim>\
             \n  <bold>$ ia-cli upload template ./files/ -o template.csv --identifier-prefix myproject</bold>\n"
        ),
    )]
    Template(TemplateArgs),

    /// List or abort incomplete multipart uploads
    #[command(
        long_about = "List or abort incomplete multipart uploads for an item. Lists by default, \
            with or without FILE: each unfinished upload with its upload ID, when it started, \
            and the parts IA holds (count and bytes). Nothing is aborted unless asked: --abort \
            aborts FILE's upload(s), --abort-all aborts every upload of the item, and --dry-run \
            shows what either would abort without aborting. There is no interactive prompt. An \
            abort tells IA to delete every part already uploaded; a rerun of the upload resumes \
            from those parts instead, so abort only what you mean to discard. An unfinished \
            upload left alone may be cleaned up by IA after 30 days or more.",
        after_long_help = cstr!(
            "<bold><underline>Examples:</underline></bold>\n\
             \n  <dim># List all incomplete uploads for an item, with parts and bytes</dim>\
             \n  <bold>$ ia-cli upload cleanup my-item</bold>\
             \n\n  <dim># List only one file's incomplete uploads (aborts nothing)</dim>\
             \n  <bold>$ ia-cli upload cleanup my-item file.zip</bold>\
             \n\n  <dim># Abort one file's incomplete upload</dim>\
             \n  <bold>$ ia-cli upload cleanup my-item file.zip --abort</bold>\
             \n\n  <dim># See what --abort-all would discard, then do it</dim>\
             \n  <bold>$ ia-cli upload cleanup my-item --abort-all --dry-run</bold>\
             \n  <bold>$ ia-cli upload cleanup my-item --abort-all</bold>\n"
        ),
    )]
    Cleanup(CleanupArgs),
}

#[derive(Debug, Args)]
pub struct ImportArgs {
    /// Path to spreadsheet file
    #[arg()]
    pub spreadsheet: PathBuf,

    /// Set metadata field (repeatable, KEY:VALUE); a field a spreadsheet row fills in replaces it for that item
    #[arg(short = 'm', long = "metadata")]
    pub metadata: Vec<String>,

    /// Additional HTTP header (repeatable, KEY:VALUE)
    #[arg(long = "header")]
    pub header: Vec<String>,

    /// Path to pre-computed MD5 checksums file
    #[arg(long = "checksum-file", alias = "checksums")]
    pub checksum_file: Option<PathBuf>,

    /// Skip derivative generation
    #[arg(long)]
    pub no_derive: bool,

    /// Don't keep old file versions
    #[arg(long)]
    pub no_backup: bool,

    /// Error if item doesn't already exist
    #[arg(long)]
    pub no_auto_make_bucket: bool,

    /// Skip the Content-MD5 header (on a single PUT, and on each part of a multipart upload)
    #[arg(long)]
    pub no_verify: bool,

    /// Don't send x-archive-size-hint
    #[arg(long)]
    pub no_size_hint: bool,

    /// Send this x-archive-size-hint (whole bytes) instead of the files' total size
    ///
    /// Without it, the first file that uploads carries the total size of all
    /// the item's files as x-archive-size-hint, which IA uses to place a new
    /// item. --size-hint sends the given number of bytes there instead,
    /// exactly as given. Refused with --no-size-hint and with a --header
    /// that sets x-archive-size-hint.
    #[arg(long, value_name = "BYTES", conflicts_with = "no_size_hint")]
    pub size_hint: Option<u64>,

    /// Skip collection existence check
    #[arg(long)]
    pub no_collection_check: bool,

    /// Force re-upload even when remote file has matching MD5 (with --no-verify too, no md5 is computed at all)
    #[arg(long)]
    pub clobber: bool,

    /// Delete the local file once IA has accepted the upload with its md5 (refused with --no-verify); a --spreadsheet rerun with the same --joblog does not need the deleted files
    #[arg(long)]
    pub delete_after_upload: bool,

    /// Upload to test_collection (auto-removed after 30 days)
    #[arg(long)]
    pub test_item: bool,

    /// When a file is sent as multipart: auto (over 100 MiB, the default), on, off, or over SIZE
    ///
    /// auto: a file larger than 100 MiB (104857600 bytes) is a multipart
    /// upload from its first attempt; a file of that size or less is a
    /// single PUT. SIZE: the same, with SIZE as the cutoff: a whole number
    /// of bytes, or a whole number followed by K, M or G (either case) for
    /// powers of 1024 (--multipart=500M sends files larger than 500 MiB as
    /// multipart); 0 is refused. on, or --multipart with no value: every
    /// file is a multipart upload. off: every file is a single PUT, as with
    /// --no-multipart. auto, on and off are lower case. A value must be
    /// attached with '=' (--multipart=500M): in '--multipart 500M' the flag
    /// has no value and 500M is the next argument. --dry-run shows which
    /// files would be multipart. Refused with --no-multipart.
    ///
    /// The path is chosen from this setting and the file's size alone. A
    /// single PUT that dies on the way is retried as a single PUT; nothing
    /// switches to multipart on failure. A file a single PUT is chosen for
    /// is sent that way even when IA holds an unfinished multipart upload
    /// of it, for example one left by an older ia-cli; 'ia-cli upload cleanup
    /// ITEM' lists such uploads.
    ///
    /// A multipart upload is sent in 100 MiB parts, each retried on its own.
    /// Before sending any part it lists the item's unfinished multipart
    /// uploads (one listing per multipart file, more than one request if IA
    /// pages it) and looks for ones of the same file name; if that listing
    /// fails for good, the file fails. A part that fails for good (IA refuses it, or
    /// its --retries run out) does not abort the upload: the parts IA
    /// already holds stay there, the error names its upload ID, and
    /// rerunning the same command resumes from the parts already on IA.
    /// 'ia-cli upload cleanup ITEM FILE --abort' discards a kept upload instead;
    /// one left alone may be cleaned up by IA after 30 days or more. A rerun
    /// resumes only when every part IA holds matches the local file by size
    /// and md5; otherwise a fresh upload starts and the stale one is left
    /// for cleanup, named in a warning.
    ///
    /// A file the item already has is skipped, as with a single PUT
    /// (--clobber uploads it anyway). Each part's md5 goes to IA with the
    /// completion request, and IA checks every part against it before
    /// accepting; an accepted completion is the upload.
    #[arg(
        long,
        value_name = "auto|on|off|SIZE",
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "on",
        value_parser = parse_multipart
    )]
    pub multipart: Option<Multipart>,

    /// Send every file as a single PUT, retried as a single PUT (same as --multipart=off)
    ///
    /// No multipart request of any kind is sent. A file with an unfinished
    /// multipart upload on IA from an earlier run is sent as a single PUT;
    /// the run does not list, resume or abort that upload ('ia-cli upload
    /// cleanup ITEM' lists it, 'ia-cli upload cleanup ITEM FILE --abort' aborts
    /// it). Refused with --multipart in any form.
    #[arg(long, conflicts_with = "multipart")]
    pub no_multipart: bool,

    /// Validate everything, upload nothing; list each file and whether it would be multipart (not in --json output)
    #[arg(long)]
    pub dry_run: bool,

    /// Retry attempts per IA-S3 request (per part of a multipart upload); a send
    /// dead for 60 s, or no answer within 120 s after the request was sent, spends one
    ///
    /// Waits between attempts are random, up to a cap that doubles from 1 s
    /// to 60 s. A Retry-After header from the server sets the wait instead,
    /// as given, even above 60 s; Retry-After: 0 means re-send at once. A
    /// dead send or an unanswered body is re-sent at once.
    #[arg(long, default_value = "10")]
    pub retries: u32,

    /// Output results as JSONL
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Clone, clap::ValueEnum)]
pub enum TemplateFormat {
    Csv,
    Tsv,
    Xlsx,
}

#[derive(Debug, Args)]
pub struct TemplateArgs {
    /// Directory to scan for files
    #[arg()]
    pub dir: PathBuf,

    /// Output file (default: stdout); its extension (.csv, .tsv, .xlsx) sets the format
    #[arg(short = 'o', long)]
    pub output: Option<PathBuf>,

    /// Output format (default: from the -o extension, else csv); with -o it must match the extension
    #[arg(long, value_enum)]
    pub format: Option<TemplateFormat>,

    /// Prefix to prepend to generated identifiers
    #[arg(long)]
    pub identifier_prefix: Option<String>,

    /// Generate identifiers from filenames
    #[arg(long)]
    pub identifier_from_filename: bool,

    /// Generate identifiers from parent directory names
    #[arg(long)]
    pub identifier_from_dirname: bool,

    /// Output template as JSONL
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct CleanupArgs {
    /// Item identifier
    #[arg()]
    pub identifier: String,

    /// Only this file's incomplete uploads (lists them; add --abort to abort)
    #[arg()]
    pub file: Option<String>,

    /// Abort FILE's incomplete upload(s); requires FILE
    #[arg(long, requires = "file", conflicts_with = "abort_all")]
    pub abort: bool,

    /// Abort every incomplete upload of the item
    #[arg(long)]
    pub abort_all: bool,

    /// Show what --abort or --abort-all would abort; abort nothing (with
    /// neither, lists)
    #[arg(long)]
    pub dry_run: bool,

    /// Output as JSONL: one object per upload (listing) or per abort
    #[arg(long)]
    pub json: bool,
}

// ─── Options before a subcommand name ────────────────────────────────────────

/// The bare-upload options the deprecated `import` takes with the same
/// meaning. `--multipart`, `--no-multipart` and `--dashboard` before
/// `import` are combined with the subcommand's in `run`.
const IMPORT_USES: [&str; 19] = [
    "json",
    "metadata",
    "header",
    "checksum_file",
    "no_derive",
    "no_backup",
    "no_auto_make_bucket",
    "no_verify",
    "no_size_hint",
    "size_hint",
    "no_collection_check",
    "clobber",
    "delete_after_upload",
    "test_item",
    "dry_run",
    "retries",
    "multipart",
    "no_multipart",
    "dashboard",
];

/// Uses the options given before a subcommand name that the subcommand
/// takes with the same meaning, and refuses the rest before any request
/// (#199): `--json` before `template`; `--json` and `--dry-run` before
/// `cleanup`; the spreadsheet-upload options before `import`. `--dashboard`
/// is left to `run`, which refuses it before `template` and `cleanup`.
pub fn fold_before_subcommand(args: &mut UploadArgs, matches: &clap::ArgMatches) -> Result<()> {
    use super::before_subcommand::{prepend, refuse, BeforeSubcommand};
    let Some(before) = BeforeSubcommand::of::<UploadArgs>(matches) else {
        return Ok(());
    };
    // A --multipart value written without '=' (`--multipart 500M import`)
    // reads as a positional before the name; `run` refuses it with the
    // advice to attach the value (#181), more useful than naming '500M'.
    if detached_multipart_value(
        argument_after_bare_multipart().as_deref(),
        args.identifier.as_deref(),
        &args.files,
    )
    .is_some()
    {
        return Ok(());
    }
    match args.command.as_mut() {
        None => Ok(()),
        Some(UploadCommand::Template(sub)) => {
            refuse(
                before.check(&["json", "dashboard"], &[]),
                args.json || sub.json,
            )?;
            sub.json |= args.json;
            Ok(())
        }
        Some(UploadCommand::Cleanup(sub)) => {
            refuse(
                before.check(&["json", "dry_run", "dashboard"], &[]),
                args.json || sub.json,
            )?;
            sub.json |= args.json;
            sub.dry_run |= args.dry_run;
            Ok(())
        }
        Some(UploadCommand::Import(sub)) => {
            let mut problems =
                before.check(&IMPORT_USES, &["checksum_file", "size_hint", "retries"]);
            // clap refuses these pairs on one side; across the name too.
            for (a, b) in [("size_hint", "no_size_hint"), ("no_size_hint", "size_hint")] {
                if before.has(a) && before.given_after(b) {
                    problems.push(format!(
                        "{} given before the subcommand 'import' cannot be used with --{} after it",
                        before.spelling(a),
                        b.replace('_', "-"),
                    ));
                }
            }
            refuse(problems, args.json || sub.json)?;
            prepend(&args.metadata, &mut sub.metadata);
            prepend(&args.header, &mut sub.header);
            if before.has("checksum_file") {
                sub.checksum_file = args.checksum_file.clone();
            }
            if before.has("size_hint") {
                sub.size_hint = args.size_hint;
            }
            if before.has("retries") {
                sub.retries = args.retries;
            }
            sub.no_derive |= args.no_derive;
            sub.no_backup |= args.no_backup;
            sub.no_auto_make_bucket |= args.no_auto_make_bucket;
            sub.no_verify |= args.no_verify;
            sub.no_size_hint |= args.no_size_hint;
            sub.no_collection_check |= args.no_collection_check;
            sub.clobber |= args.clobber;
            sub.delete_after_upload |= args.delete_after_upload;
            sub.test_item |= args.test_item;
            sub.dry_run |= args.dry_run;
            sub.json |= args.json;
            Ok(())
        }
    }
}

// ─── Run ─────────────────────────────────────────────────────────────────────

pub async fn run(
    client: &IaClient,
    args: UploadArgs,
    quiet: u8,
    jobs: usize,
    joblog_path: Option<PathBuf>,
    no_resume: bool,
) -> Result<()> {
    // --json may come after `import`, --dashboard only before it.
    let json_anywhere =
        args.json || matches!(&args.command, Some(UploadCommand::Import(sub)) if sub.json);
    if json_anywhere && args.dashboard {
        bail!("--json and --dashboard are mutually exclusive");
    }
    // A --multipart value written without '=' is read as a positional;
    // refuse before any request (#181).
    if let Some(message) = detached_multipart_value(
        argument_after_bare_multipart().as_deref(),
        args.identifier.as_deref(),
        &args.files,
    ) {
        let json =
            args.json || matches!(&args.command, Some(UploadCommand::Import(sub)) if sub.json);
        let err = ia_core::IaError::InvalidArgument(message);
        if json {
            ia_core::write_json_error(&err);
            std::process::exit(1);
        }
        return Err(err.into());
    }
    #[cfg(feature = "tui")]
    if args.dashboard {
        let is_spreadsheet =
            args.spreadsheet.is_some() || matches!(args.command, Some(UploadCommand::Import(_)));
        match &args.command {
            None if is_spreadsheet => {
                // Dashboard supported for spreadsheet — handled in run_import
            }
            None => {
                // Dashboard supported for bare upload — handled in run_bare_upload
            }
            Some(UploadCommand::Template(_) | UploadCommand::Cleanup(_)) => {
                bail!("--dashboard is only supported for bare upload and --spreadsheet");
            }
            Some(UploadCommand::Import(_)) => {
                // Dashboard supported for deprecated import — handled in run_import
            }
        }
    }

    #[cfg(not(feature = "tui"))]
    if args.dashboard {
        bail!(
            "Dashboard mode requires the 'tui' feature. Rebuild with: cargo build --features tui"
        );
    }

    // Deprecated `import` subcommand → redirect to --spreadsheet path
    if let Some(UploadCommand::Import(sub)) = args.command {
        eprintln!(
            "{}: 'ia-cli upload import' is deprecated, use 'ia-cli upload --spreadsheet <FILE>' instead",
            style("warning").yellow().bold(),
        );
        // --multipart / --no-multipart may stand before 'import' as well as
        // after it; both positions count, and clap's rules apply across them.
        let (multipart, no_multipart) = match import_multipart_flags(
            args.multipart,
            args.no_multipart,
            sub.multipart,
            sub.no_multipart,
        ) {
            Ok(flags) => flags,
            Err(message) => clap::Error::raw(
                clap::error::ErrorKind::ArgumentConflict,
                format!("{message}\n"),
            )
            .exit(),
        };
        // Build an UploadArgs from the ImportArgs for run_import
        let merged = UploadArgs {
            spreadsheet: Some(sub.spreadsheet),
            identifier: None,
            files: vec![],
            metadata: sub.metadata,
            header: sub.header,
            remote_name: None,
            remote_dir: None,
            keep_directories: false,
            no_derive: sub.no_derive,
            no_backup: sub.no_backup,
            no_auto_make_bucket: sub.no_auto_make_bucket,
            no_verify: sub.no_verify,
            no_size_hint: sub.no_size_hint,
            size_hint: sub.size_hint,
            no_collection_check: sub.no_collection_check,
            checksum_file: sub.checksum_file,
            clobber: sub.clobber,
            delete_after_upload: sub.delete_after_upload,
            test_item: sub.test_item,
            open_after_upload: false,
            dry_run: sub.dry_run,
            retries: sub.retries,
            json: sub.json,
            multipart,
            no_multipart,
            dashboard: args.dashboard,
            command: None,
        };
        return run_import(client, &merged, quiet, jobs, joblog_path, no_resume).await;
    }

    if args.spreadsheet.is_some() {
        return run_import(client, &args, quiet, jobs, joblog_path, no_resume).await;
    }

    match args.command {
        Some(UploadCommand::Template(sub)) => run_template(sub),
        Some(UploadCommand::Cleanup(sub)) => run_cleanup(client, sub).await,
        Some(UploadCommand::Import(_)) => unreachable!("handled above"),
        None => run_bare_upload(client, args, quiet, jobs, joblog_path, no_resume).await,
    }
}

// ─── Bare upload ─────────────────────────────────────────────────────────────

async fn run_bare_upload(
    client: &IaClient,
    args: UploadArgs,
    quiet: u8,
    jobs: usize,
    joblog_path: Option<PathBuf>,
    no_resume: bool,
) -> Result<()> {
    let identifier = args
        .identifier
        .as_deref()
        .ok_or_else(|| anyhow::anyhow!("identifier is required for upload"))?;

    if args.files.is_empty() {
        bail!("no files provided. Pass file paths as arguments, or use '-' for stdin.");
    }

    // Parse -m metadata as key:value pairs
    let metadata = parse_key_values(&args.metadata)?;

    // Parse --header as key:value pairs
    let headers = parse_key_values(&args.header)?;
    check_size_hint_header(args.size_hint, &headers)?;

    // --delete-after-upload forces verify — non-negotiable data safety invariant
    if args.delete_after_upload && args.no_verify {
        bail!(
            "--delete-after-upload requires verification (Content-MD5).\n\
             Cannot combine with --no-verify — refusing to delete local files \
             without server-side integrity confirmation."
        );
    }

    let checksum_file = args
        .checksum_file
        .as_ref()
        .map(|p| load_checksums(p))
        .transpose()?;

    // Handle stdin ('-' as file arg)
    let (files, _temp_file) = handle_stdin_files(&args.files, args.remote_name.as_deref())?;

    // Build UploadOpts
    let opts = {
        let mut o = UploadOpts::default();
        o.metadata = metadata;
        o.remote_name = args.remote_name.clone();
        o.remote_dir = args.remote_dir.clone();
        o.keep_directories = args.keep_directories;
        o.verify = !args.no_verify;
        o.checksum = !args.clobber;
        o.checksum_file = checksum_file;
        o.delete_after_upload = args.delete_after_upload;
        o.no_derive = args.no_derive;
        o.no_backup = args.no_backup;
        o.no_auto_make_bucket = args.no_auto_make_bucket;
        o.no_size_hint = args.no_size_hint;
        o.size_hint = args.size_hint;
        o.no_collection_check = args.no_collection_check;
        o.test_item = args.test_item;
        o.multipart = multipart_setting(&args);
        o.retries = args.retries;
        o.headers = headers;
        o.dry_run = args.dry_run;
        o
    };

    // Build auto-resume skip set from joblog (if available)
    let skip_set = build_skip_set(&joblog_path, no_resume, quiet)?;

    // Dry run (interactive): validate and print what would be uploaded
    if opts.dry_run && !args.json {
        let results = upload_item(client, identifier, &files, &opts, None, None, None, 1, None)
            .await
            .context(format!("failed to validate upload to {identifier}"))?;
        print_dry_run_results(identifier, &results, &opts.metadata, opts.multipart);
        return Ok(());
    }

    // Dashboard mode — hand off to the TUI and return early
    #[cfg(feature = "tui")]
    if args.dashboard {
        return crate::tui::run_upload_tui(
            client,
            vec![identifier.to_string()],
            vec![files.clone()],
            opts,
            1,
            skip_set,
            joblog_path.as_deref(),
            jobs,
        )
        .await;
    }

    // Open joblog writer if path provided
    let joblog = joblog_path
        .as_ref()
        .map(|p| JoblogWriter::open(p))
        .transpose()
        .context("failed to open joblog")?;

    // Set up progress display
    let display: Option<Arc<crate::output::UploadDisplay>> = if !args.json && quiet == 0 {
        Some(Arc::new(crate::output::UploadDisplay::new(
            identifier,
            opts.dry_run,
        )))
    } else {
        None
    };
    let progress_ref: Option<Arc<dyn Fn(UploadProgress) + Send + Sync>> =
        display.as_ref().map(|d| {
            let d = Arc::clone(d);
            Arc::new(move |p: UploadProgress| {
                d.update(p);
            }) as Arc<dyn Fn(UploadProgress) + Send + Sync>
        });

    // Stream results to joblog as each file completes (not after item finishes).
    let on_result: Option<OnResultCallback> = joblog.as_ref().map(|jl| {
        let jl = jl.clone();
        Arc::new(move |r: &ia_core::upload::UploadResult| {
            write_upload_result(&jl, r);
        }) as Arc<dyn Fn(&ia_core::upload::UploadResult) + Send + Sync>
    });

    let results = upload_item(
        client,
        identifier,
        &files,
        &opts,
        progress_ref,
        skip_set.as_deref(),
        on_result,
        1, // sequential in non-dashboard mode
        None,
    )
    .await
    .context(format!("failed to upload to {identifier}"))?;

    // Finish display (prints summary)
    if let Some(d) = &display {
        d.finish();
    }

    // Handle results: JSON output, failure detection
    // (joblog already written per-file via on_result callback)
    let had_failure = if args.json {
        output_results(&results, true, quiet, None)?
    } else {
        let failure = check_failures_and_log(&results, None);
        // quiet==1 summary (display handles quiet==0)
        if quiet == 1 {
            let (uploaded, skipped, resumed, failed, total_bytes) = summarize_results(&results);
            let total_ms: u64 = results.iter().map(|r| r.elapsed_ms).max().unwrap_or(0);
            eprintln!(
                "{}  {} uploaded, {} skipped, {} resumed, {} failed ({}) in {:.1}s",
                identifier,
                uploaded,
                skipped,
                resumed,
                failed,
                crate::output::format_bytes(total_bytes),
                total_ms as f64 / 1000.0,
            );
        }
        failure
    };

    // Open in browser if requested
    if args.open_after_upload && !had_failure {
        let url = format!("https://archive.org/details/{identifier}");
        let result = if cfg!(target_os = "macos") {
            std::process::Command::new("open").arg(&url).spawn()
        } else if cfg!(target_os = "linux") {
            std::process::Command::new("xdg-open").arg(&url).spawn()
        } else if cfg!(target_os = "windows") {
            std::process::Command::new("cmd")
                .args(["/C", "start", &url])
                .spawn()
        } else {
            eprintln!("--open-after-upload is not supported on this platform");
            return Ok(());
        };
        if let Err(e) = result {
            eprintln!("failed to open browser: {e}");
        }
    }

    if had_failure {
        std::process::exit(1);
    }

    Ok(())
}

// ─── Import ──────────────────────────────────────────────────────────────────

async fn run_import(
    client: &IaClient,
    args: &UploadArgs,
    quiet: u8,
    jobs: usize,
    joblog_path: Option<PathBuf>,
    no_resume: bool,
) -> Result<()> {
    let spreadsheet = args
        .spreadsheet
        .as_ref()
        .context("spreadsheet path required")?;
    let rows = read_spreadsheet_rows(spreadsheet).context(format!(
        "failed to read spreadsheet: {}",
        spreadsheet.display()
    ))?;

    if rows.is_empty() {
        bail!("spreadsheet is empty — no records to upload");
    }
    // Checks only a spreadsheet upload needs, before the dry run, the
    // dashboard and the upload part ways, so each of them refuses alike.
    check_spreadsheet_rows(&rows)?;
    // Grouped once, keeping each item's first row for the messages.
    let groups = group_records_with_rows(rows)?;

    // Build auto-resume skip set from joblog (if available)
    let skip_set = build_skip_set(&joblog_path, no_resume, quiet)?;

    // Parse extra -m metadata and --header
    let extra_metadata = parse_key_values(&args.metadata)?;
    let headers = parse_key_values(&args.header)?;
    check_size_hint_header(args.size_hint, &headers)?;

    // --delete-after-upload forces verify — non-negotiable data safety invariant
    if args.delete_after_upload && args.no_verify {
        bail!(
            "--delete-after-upload requires verification (Content-MD5).\n\
             Cannot combine with --no-verify — refusing to delete local files \
             without server-side integrity confirmation."
        );
    }

    let checksum_file = args
        .checksum_file
        .as_ref()
        .map(|p| load_checksums(p))
        .transpose()?;

    let opts = {
        let mut o = UploadOpts::default();
        o.metadata = extra_metadata;
        o.headers = headers;
        o.checksum_file = checksum_file;
        o.verify = !args.no_verify;
        o.checksum = !args.clobber;
        o.delete_after_upload = args.delete_after_upload;
        o.no_derive = args.no_derive;
        o.no_backup = args.no_backup;
        o.no_auto_make_bucket = args.no_auto_make_bucket;
        o.no_size_hint = args.no_size_hint;
        o.size_hint = args.size_hint;
        o.no_collection_check = args.no_collection_check;
        o.test_item = args.test_item;
        o.multipart = multipart_setting(args);
        o.retries = args.retries;
        o.dry_run = args.dry_run;
        o
    };

    // Dry run (interactive): validate and print what would be uploaded
    if opts.dry_run && !args.json {
        return run_import_dry_run(client, groups, &opts, skip_set.as_deref()).await;
    }

    // Dashboard mode — hand off to the TUI and return early
    #[cfg(feature = "tui")]
    if args.dashboard {
        return crate::tui::run_upload_batch_tui(
            client,
            groups,
            opts,
            jobs,
            skip_set,
            joblog_path.as_deref(),
        )
        .await;
    }
    #[cfg(not(feature = "tui"))]
    let _ = args.dashboard;

    // Open joblog writer if path provided
    let joblog = joblog_path
        .as_ref()
        .map(|p| JoblogWriter::open(p))
        .transpose()
        .context("failed to open joblog")?;

    let json_mode = args.json;

    // Set aside the rows the joblog records as uploaded whose files are
    // gone (#261) before counting the items, so that the header counts
    // only items with something left to send.
    let (groups, resumed) = set_aside_uploaded(groups, &opts, skip_set.as_deref());

    // Count unique identifiers for the batch display header
    let item_count = groups.len();

    // Set up batch progress display
    let batch_display: Option<std::sync::Arc<crate::output::UploadBatchDisplay>> =
        if !json_mode && quiet == 0 {
            Some(Arc::new(crate::output::UploadBatchDisplay::new(
                item_count, jobs,
            )))
        } else {
            None
        };
    let progress_ref: Option<std::sync::Arc<dyn Fn(UploadProgress) + Send + Sync>> =
        batch_display.as_ref().map(|bd| {
            let bd = std::sync::Arc::clone(bd);
            std::sync::Arc::new(move |p: UploadProgress| {
                bd.update(p);
            }) as std::sync::Arc<dyn Fn(UploadProgress) + Send + Sync>
        });

    // Stream results to joblog as each file completes (not after batch finishes).
    // This ensures Ctrl-C doesn't lose progress.
    let on_result: Option<OnResultCallback> = joblog.as_ref().map(|jl| {
        let jl = jl.clone();
        Arc::new(move |r: &ia_core::upload::UploadResult| {
            write_upload_result(&jl, r);
        }) as Arc<dyn Fn(&ia_core::upload::UploadResult) + Send + Sync>
    });

    let start = std::time::Instant::now();
    let mut results = resumed;
    if !groups.is_empty() {
        results.extend(
            upload_groups(
                client,
                groups,
                &opts,
                jobs,
                progress_ref,
                skip_set,
                on_result,
            )
            .await
            .context("batch upload failed")?,
        );
    }
    let elapsed = start.elapsed();

    // Finish batch display (prints summary)
    if let Some(bd) = &batch_display {
        bd.finish(&results, elapsed);
    }

    // Handle results: JSON output, failure detection
    // (joblog already written per-file via on_result callback)
    let had_failure = if json_mode {
        output_results(&results, true, quiet, None)?
    } else {
        let failure = check_failures_and_log(&results, None);
        // quiet==1 summary (batch display handles quiet==0)
        if quiet == 1 {
            let (uploaded, skipped, resumed, failed, total_bytes) = summarize_results(&results);
            eprintln!(
                "{} {} uploaded, {} skipped, {} resumed, {} failed ({})",
                if failure {
                    style("done").red().bold().to_string()
                } else {
                    style("done").green().bold().to_string()
                },
                uploaded,
                skipped,
                resumed,
                failed,
                crate::output::format_bytes(total_bytes),
            );
        }
        failure
    };

    if had_failure {
        std::process::exit(1);
    }

    Ok(())
}

/// Refuse what the upload of a spreadsheet would fail on or lose later,
/// before any request, listing every problem: a column whose name cannot
/// be sent as a metadata name (#250), and two rows of one item that give
/// two different files one name in the item (#251).
fn check_spreadsheet_rows(rows: &[NumberedRecord]) -> Result<()> {
    let mut problems = Vec::new();

    let columns: std::collections::BTreeSet<&str> = rows
        .iter()
        .flat_map(|(_, (_, fields))| fields.keys().map(String::as_str))
        .filter(|c| *c != "file" && !c.eq_ignore_ascii_case(REMOTE_NAME_COLUMN))
        .collect();
    for column in columns {
        // An indexed column (`subject[2]`) is sent under its field name.
        let field = ia_core::metadata::write::parse_indexed_key(column)
            .map_or_else(|| column.to_string(), |(field, _)| field);
        if ia_core::upload::headers::encode_metadata_headers(&[(field, "x".into())]).is_err() {
            problems.push(format!(
                "column '{column}' is not a valid metadata name: a name may use letters \
                 a-z, digits, '-', '_' and '.' (also ! # $ % & ' * + ^ ` | ~), but no \
                 spaces, accented letters or other punctuation; for example 'call_number'"
            ));
        }
    }

    problems.extend(name_clashes(rows));

    if problems.is_empty() {
        Ok(())
    } else {
        bail!("batch validation failed:\n  {}", problems.join("\n  "))
    }
}

/// Two rows of one item whose files get the same name in the item, so
/// that one upload replaces the other. A file's name is its `REMOTE_NAME`,
/// else its file name without the folder; a spreadsheet upload sets no
/// remote directory. A row whose `file` is a folder stands for every file
/// the upload finds in it (`expand_files`, the walk the upload uses), each
/// named by its file name. The same file reached from two rows is not a
/// clash. A missing file is left to `validate_groups`, which reports it.
fn name_clashes(rows: &[NumberedRecord]) -> Vec<String> {
    use std::collections::{BTreeMap, HashMap};

    /// The first file given a name in an item.
    struct First {
        row: usize,
        file: PathBuf,
        on_disk: PathBuf,
        /// Whether the row names a folder.
        folder: bool,
    }

    // identifier → name in the item → the first file given that name
    let mut seen: BTreeMap<&str, HashMap<String, First>> = BTreeMap::new();
    let mut problems = Vec::new();
    for (row, (identifier, fields)) in rows {
        let Some(file) = fields.get("file") else {
            continue;
        };
        let path = PathBuf::from(file);
        let remote = fields
            .iter()
            .find(|(k, v)| k.eq_ignore_ascii_case(REMOTE_NAME_COLUMN) && !v.is_empty())
            .map(|(_, v)| v.clone());
        // A REMOTE_NAME on a folder row is refused by validate_groups.
        let folder = path.is_dir();
        let files: Vec<(PathBuf, Option<String>)> = if folder {
            match ia_core::fs_util::expand_files(std::slice::from_ref(&path)) {
                Ok(found) => found.into_iter().map(|f| (f, None)).collect(),
                Err(_) => continue,
            }
        } else {
            vec![(path, remote)]
        };
        for (local, remote) in files {
            if !local.is_file() {
                continue;
            }
            let Some(name) =
                remote.or_else(|| local.file_name().map(|n| n.to_string_lossy().into_owned()))
            else {
                continue;
            };
            let on_disk = std::fs::canonicalize(&local).unwrap_or_else(|_| local.clone());
            let names = seen.entry(identifier).or_default();
            match names.get(&name) {
                Some(first) if first.on_disk != on_disk => {
                    let first_row = first.row;
                    let files = format!("{} and {}", first.file.display(), local.display());
                    // A folder row cannot take a REMOTE_NAME, so the fix
                    // is to give its files rows of their own.
                    problems.push(if first_row == *row {
                        format!(
                            "{identifier}: row {row} names a folder holding two files named \
                             '{name}' ({files}), so one would replace the other; list those \
                             files on rows of their own and give one of them a different \
                             {REMOTE_NAME_COLUMN}"
                        )
                    } else {
                        let advice = match (first.folder, folder) {
                            (false, _) => format!(
                                "give the file on row {first_row} a different {REMOTE_NAME_COLUMN}"
                            ),
                            (true, false) => format!(
                                "give the file on row {row} a different {REMOTE_NAME_COLUMN}"
                            ),
                            (true, true) => format!(
                                "list those files on rows of their own and give one of them \
                                 a different {REMOTE_NAME_COLUMN}"
                            ),
                        };
                        format!(
                            "{identifier}: rows {first_row} and {row} both upload a file as \
                             '{name}' ({files}), so one would replace the other; {advice}"
                        )
                    });
                }
                Some(_) => {}
                None => {
                    names.insert(
                        name,
                        First {
                            row: *row,
                            file: local,
                            on_disk,
                            folder,
                        },
                    );
                }
            }
        }
    }
    problems
}

// ─── Template ────────────────────────────────────────────────────────────────

// ─── Dry-run display ─────────────────────────────────────────────────────────

/// Dry-run for batch import: validate groups and print what would be uploaded.
///
/// The rows the real run sets aside because the joblog records their files
/// as uploaded and they are no longer on disk (#261) are set aside here
/// too, so the dry run accepts the reruns the real run accepts.
async fn run_import_dry_run(
    client: &IaClient,
    groups: Vec<ItemGroup>,
    opts: &UploadOpts,
    skip_set: Option<&SkipSet>,
) -> Result<()> {
    let (groups, resumed) = set_aside_uploaded(groups, opts, skip_set);
    if !resumed.is_empty() {
        eprintln!(
            "{} {} {} the joblog records as uploaded {} no longer on disk; not listed",
            style("▸").cyan(),
            resumed.len(),
            if resumed.len() == 1 { "file" } else { "files" },
            if resumed.len() == 1 { "is" } else { "are" },
        );
    }
    if groups.is_empty() {
        eprintln!("{}", style("Validation passed.").green());
        return Ok(());
    }
    validate_batch(client, &groups, opts).await?;

    // Check that the collections the upload would send exist (unless
    // --no-collection-check): the rows merged with -m, as the upload
    // checks them (#259).
    check_batch_collections(client, &groups, opts).await?;

    // Compute totals and per-group file info
    let mut total_files = 0usize;
    let mut total_bytes = 0u64;

    struct GroupInfo {
        group_bytes: u64,
        file_details: Vec<(String, u64)>,
    }

    let mut infos: Vec<GroupInfo> = Vec::new();
    for group in &groups {
        let mut group_bytes = 0u64;
        let mut file_details = Vec::new();
        total_files += group.files.len();

        for (file, remote_name) in group.files.iter().zip(&group.remote_names) {
            let size = std::fs::metadata(file)
                .map(|m| m.len())
                .context(format!("cannot read file: {}", file.display()))?;
            let name = remote_name.clone().unwrap_or_else(|| {
                file.file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| file.display().to_string())
            });
            file_details.push((name, size));
            group_bytes += size;
        }
        total_bytes += group_bytes;
        infos.push(GroupInfo {
            group_bytes,
            file_details,
        });
    }

    // Header
    eprintln!(
        "{} {} — {} items, {} files ({})",
        style("⊘").dim(),
        style("Dry run").bold(),
        style(groups.len()).bold(),
        total_files,
        crate::output::format_bytes(total_bytes),
    );

    // Per-item details
    for (group, info) in groups.iter().zip(infos.iter()) {
        eprintln!();
        let file_word = if group.files.len() == 1 {
            "file"
        } else {
            "files"
        };
        eprintln!(
            "  {}  {} {}  {}",
            style(&group.identifier).bold(),
            group.files.len(),
            style(file_word).dim(),
            style(crate::output::format_bytes(info.group_bytes)).dim(),
        );

        // Metadata as the upload sends it (ItemGroup::item_opts)
        print_metadata(&group.item_opts(opts).metadata, 4);

        // Files, and how each would be sent
        for (name, size) in &info.file_details {
            eprintln!(
                "    {} {}  {}  {}",
                style("→").dim(),
                name,
                style(crate::output::format_bytes(*size)).dim(),
                style(send_path(opts.multipart, *size)).dim(),
            );
        }

        eprintln!(
            "    {}",
            style(format!("https://archive.org/details/{}", group.identifier)).dim(),
        );
    }

    eprintln!();
    eprintln!("{}", style("Validation passed.").green());
    Ok(())
}

/// How a file of `size` bytes would be sent under `multipart`, for dry runs.
fn send_path(multipart: Multipart, size: u64) -> &'static str {
    if multipart.is_multipart(size) {
        "multipart"
    } else {
        "single PUT"
    }
}

/// Print dry-run results for a single-item upload.
fn print_dry_run_results(
    identifier: &str,
    results: &[UploadResult],
    metadata: &[(String, String)],
    multipart: Multipart,
) {
    let total_bytes: u64 = results.iter().map(|r| r.bytes).sum();
    let file_word = if results.len() == 1 { "file" } else { "files" };
    eprintln!(
        "{} {} — {} {} ({}) → {}",
        style("⊘").dim(),
        style("Dry run").bold(),
        results.len(),
        file_word,
        crate::output::format_bytes(total_bytes),
        style(identifier).bold(),
    );
    eprintln!();

    // Metadata
    print_metadata(metadata, 2);

    // Files with remote keys, and how each would be sent
    for r in results {
        eprintln!(
            "  {} {}  {}  {}",
            style("→").dim(),
            r.key,
            style(crate::output::format_bytes(r.bytes)).dim(),
            style(send_path(multipart, r.bytes)).dim(),
        );
    }

    eprintln!(
        "  {}",
        style(format!("https://archive.org/details/{identifier}")).dim(),
    );
    eprintln!();
    eprintln!("{}", style("Validation passed.").green());
}

/// Print metadata key-value pairs with aligned columns.
fn print_metadata(metadata: &[(String, String)], indent: usize) {
    if metadata.is_empty() {
        return;
    }
    let max_key_len = metadata.iter().map(|(k, _)| k.len()).max().unwrap_or(0);
    let pad = " ".repeat(indent);
    for (key, value) in metadata {
        eprintln!(
            "{pad}{:<width$}  {}",
            style(format!("{key}:")).dim(),
            value,
            width = max_key_len + 1, // +1 for the colon
        );
    }
}

fn run_template(args: TemplateArgs) -> Result<()> {
    let template_opts = TemplateOpts {
        identifier_prefix: args.identifier_prefix,
        identifier_from_filename: args.identifier_from_filename,
        identifier_from_dirname: args.identifier_from_dirname,
    };

    let rows = generate_template(&args.dir, &template_opts)
        .context(format!("failed to scan directory: {}", args.dir.display()))?;

    if rows.is_empty() {
        bail!("no files found in {}", args.dir.display());
    }

    let format = template_format(args.format.as_ref(), args.output.as_deref())?;
    if args.json {
        for row in &rows {
            println!(
                "{}",
                serde_json::to_string(row).context("failed to serialize template row")?
            );
        }
        return Ok(());
    }

    match format {
        TemplateFormat::Csv | TemplateFormat::Tsv => {
            let is_tsv = matches!(format, TemplateFormat::Tsv);
            if let Some(ref output_path) = args.output {
                let file = std::fs::File::create(output_path)
                    .context(format!("failed to create {}", output_path.display()))?;
                let mut writer = std::io::BufWriter::new(file);
                if is_tsv {
                    write_template_tsv(&rows, &mut writer)?;
                } else {
                    write_template_csv(&rows, &mut writer)
                        .context("failed to write CSV template")?;
                }
                eprintln!(
                    "{} Wrote {} rows to {}",
                    style("✓").green(),
                    rows.len(),
                    output_path.display(),
                );
            } else {
                let stdout = std::io::stdout();
                let mut writer = std::io::BufWriter::new(stdout.lock());
                if is_tsv {
                    write_template_tsv(&rows, &mut writer)?;
                } else {
                    write_template_csv(&rows, &mut writer)
                        .context("failed to write CSV template")?;
                }
            }
        }
        TemplateFormat::Xlsx => {
            let output_path = args
                .output
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("--output is required for xlsx format"))?;
            write_template_xlsx(&rows, output_path)?;
            eprintln!(
                "{} Wrote {} rows to {}",
                style("✓").green(),
                rows.len(),
                output_path.display(),
            );
        }
    }

    Ok(())
}

/// The format a template is written in: with `-o`, the output file's
/// extension, which `--format` must agree with; without, `--format`
/// (default CSV). Checked before anything is written, so a refused name
/// leaves no file behind.
fn template_format(
    format: Option<&TemplateFormat>,
    output: Option<&std::path::Path>,
) -> Result<TemplateFormat> {
    let Some(output) = output else {
        return Ok(format.cloned().unwrap_or(TemplateFormat::Csv));
    };
    let ext = output
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_lowercase();
    let from_ext = match ext.as_str() {
        "csv" => TemplateFormat::Csv,
        "tsv" => TemplateFormat::Tsv,
        "xlsx" => TemplateFormat::Xlsx,
        _ => bail!(
            "cannot write a template to {}: the file name must end in .csv, .tsv or .xlsx",
            output.display()
        ),
    };
    match format {
        Some(given) if std::mem::discriminant(given) != std::mem::discriminant(&from_ext) => {
            let name = |f: &TemplateFormat| match f {
                TemplateFormat::Csv => "csv",
                TemplateFormat::Tsv => "tsv",
                TemplateFormat::Xlsx => "xlsx",
            };
            bail!(
                "--format {} does not match the output file {} (.{ext}); \
                 leave out --format, or end the file name in .{}",
                name(given),
                output.display(),
                name(given),
            )
        }
        _ => Ok(from_ext),
    }
}

// ─── Cleanup ─────────────────────────────────────────────────────────────────

async fn run_cleanup(client: &IaClient, args: CleanupArgs) -> Result<()> {
    let json = args.json;
    match run_cleanup_inner(client, args).await {
        Ok(()) => Ok(()),
        // Under --json the error is the JSON error object on stderr, not
        // anyhow's plain text (AGENTS.md, "--json Output"). The code comes
        // from the IaError at the root; the message keeps the context chain.
        Err(e) if json => {
            let code = e
                .downcast_ref::<ia_core::IaError>()
                .map(|ia| ia.to_json_error().error.code)
                .unwrap_or_else(|| "error".to_string());
            let err_json = serde_json::json!({
                "error": {"code": code, "message": format!("{e:#}")}
            });
            eprintln!("{}", serde_json::to_string(&err_json).unwrap_or_default());
            std::process::exit(1);
        }
        Err(e) => Err(e),
    }
}

async fn run_cleanup_inner(client: &IaClient, args: CleanupArgs) -> Result<()> {
    let uploads = ia_core::upload::multipart::list_uploads(client, &args.identifier).await?;

    // Narrow to one file when asked.
    let targets: Vec<_> = match &args.file {
        Some(file) => uploads.into_iter().filter(|u| u.key == *file).collect(),
        None => uploads,
    };

    if targets.is_empty() {
        // JSONL: nothing to list is no lines.
        if !args.json {
            match &args.file {
                Some(file) => eprintln!(
                    "{} No incomplete uploads of '{}' for {}",
                    style("✓").green(),
                    file,
                    args.identifier,
                ),
                None => eprintln!(
                    "{} No incomplete multipart uploads for {}",
                    style("✓").green(),
                    args.identifier,
                ),
            }
        }
        return Ok(());
    }

    // A key IA lists but ia-core refuses to send (an empty segment or a
    // leading '/' left by an earlier version, #96, #100) cannot be listed or
    // aborted. Name it and leave that upload on IA rather than fail the
    // whole command.
    let (targets, refused): (Vec<_>, Vec<_>) = targets
        .into_iter()
        .map(|u| {
            let check = ia_core::upload::validate_key(&u.key);
            (u, check)
        })
        .partition(|(_, check)| check.is_ok());
    for (u, check) in &refused {
        if let Err(e) = check {
            eprintln!(
                "{}: upload {} is left on IA: {e}",
                style("warning").yellow().bold(),
                u.upload_id,
            );
        }
    }
    let targets: Vec<_> = targets.into_iter().map(|(u, _)| u).collect();
    if targets.is_empty() {
        return Ok(());
    }

    // What IA holds for each upload: the listing shows it, and an abort
    // says what it discarded. One failed listing fails the command: a
    // partial answer here would hide the state the user came to see.
    let mut described = Vec::with_capacity(targets.len());
    for u in targets {
        let parts =
            ia_core::upload::multipart::list_parts(client, &args.identifier, &u.key, &u.upload_id)
                .await
                .with_context(|| {
                    format!("listing the parts of upload {} ({})", u.upload_id, u.key)
                })?;
        let bytes: u64 = parts.iter().map(|p| p.size).sum();
        described.push((u, parts.len(), bytes));
    }

    let aborting = args.abort || args.abort_all;
    if !aborting {
        if args.json {
            for (u, parts, bytes) in &described {
                let json = serde_json::json!({
                    "key": u.key,
                    "upload_id": u.upload_id,
                    "initiated": u.initiated,
                    "parts": parts,
                    "bytes": bytes,
                });
                println!("{}", serde_json::to_string(&json)?);
            }
        } else {
            eprintln!(
                "{} {} incomplete multipart upload(s) for {}:",
                style("▸").cyan(),
                described.len(),
                args.identifier,
            );
            for (u, parts, bytes) in &described {
                eprintln!(
                    "  {} {} (initiated: {}, {}, {})",
                    u.upload_id,
                    u.key,
                    u.initiated,
                    plural(*parts, "part"),
                    crate::output::format_bytes(*bytes),
                );
            }
            if args.file.is_some() {
                // --abort takes every upload of FILE, so say how many.
                let these = if described.len() == 1 {
                    "this upload"
                } else {
                    "these uploads"
                };
                eprintln!("\nNothing aborted. Add --abort to abort {these}.");
            } else {
                eprintln!("\nNothing aborted. Use --abort with FILE, or --abort-all, to abort.");
            }
        }
        return Ok(());
    }

    let total = described.len();
    for (done, (u, parts, bytes)) in described.iter().enumerate() {
        if !args.dry_run {
            ia_core::upload::multipart::abort_upload(
                client,
                &args.identifier,
                &u.key,
                &u.upload_id,
            )
            .await
            .with_context(|| {
                format!(
                    "aborting {}/{} ({}): {done} of {total} aborted; earlier aborts stand, the \
                     rest are left on IA; rerun to continue",
                    args.identifier, u.key, u.upload_id
                )
            })?;
        }
        let action = if args.dry_run {
            "would_abort"
        } else {
            "aborted"
        };
        if args.json {
            let json = serde_json::json!({
                "action": action,
                "identifier": args.identifier,
                "key": u.key,
                "upload_id": u.upload_id,
                "parts": parts,
                "bytes": bytes,
            });
            println!("{}", serde_json::to_string(&json)?);
        } else {
            eprintln!(
                " {} {} {}/{} ({}, {}, {})",
                if args.dry_run {
                    style("⊘").dim()
                } else {
                    style("✓").green()
                },
                if args.dry_run {
                    "would abort"
                } else {
                    "aborted"
                },
                args.identifier,
                u.key,
                u.upload_id,
                plural(*parts, "part"),
                crate::output::format_bytes(*bytes),
            );
        }
    }

    Ok(())
}

/// "1 part" / "2 parts".
fn plural(n: usize, word: &str) -> String {
    if n == 1 {
        format!("1 {word}")
    } else {
        format!("{n} {word}s")
    }
}

// ─── Helpers ─────────────────────────────────────────────────────────────────

/// Write results to joblog and return whether any file failed.
fn check_failures_and_log(results: &[UploadResult], joblog: Option<&JoblogWriter>) -> bool {
    let mut had_failure = false;
    for r in results {
        if matches!(r.status, UploadStatus::Failed(_)) {
            had_failure = true;
        }
        if let Some(jl) = joblog {
            write_upload_result(jl, r);
        }
    }
    had_failure
}

/// Output upload results: print per-line (JSON or human), write to joblog.
/// Returns whether any file failed.
fn output_results(
    results: &[UploadResult],
    json_mode: bool,
    quiet: u8,
    joblog: Option<&JoblogWriter>,
) -> Result<bool> {
    let mut had_failure = false;
    for r in results {
        if matches!(r.status, UploadStatus::Failed(_)) {
            had_failure = true;
        }

        if json_mode {
            match &r.status {
                UploadStatus::Failed(msg) => {
                    // Use project error convention for failures → stderr
                    let err_json = serde_json::json!({
                        "error": {
                            "code": "upload_failed",
                            "message": msg,
                            "identifier": r.identifier,
                            "key": r.key,
                        }
                    });
                    eprintln!("{}", serde_json::to_string(&err_json).unwrap_or_default());
                }
                _ => {
                    // Success/skip/dry-run go to stdout as JSONL
                    let json =
                        serde_json::to_string(r).context("failed to serialize upload result")?;
                    println!("{json}");
                }
            }
        } else if quiet == 0 {
            print_result_line(r);
        }

        if let Some(jl) = joblog {
            write_upload_result(jl, r);
        }
    }
    Ok(had_failure)
}

/// Compute summary counts from upload results.
fn summarize_results(results: &[UploadResult]) -> (usize, usize, usize, usize, u64) {
    let uploaded = results
        .iter()
        .filter(|r| matches!(r.status, UploadStatus::Uploaded))
        .count();
    let skipped = results
        .iter()
        .filter(|r| matches!(r.status, UploadStatus::Skipped))
        .count();
    let resumed = results
        .iter()
        .filter(|r| matches!(r.status, UploadStatus::Resumed))
        .count();
    let failed = results
        .iter()
        .filter(|r| matches!(r.status, UploadStatus::Failed(_)))
        .count();
    let total_bytes: u64 = results
        .iter()
        .filter(|r| matches!(r.status, UploadStatus::Uploaded))
        .map(|r| r.bytes)
        .sum();
    (uploaded, skipped, resumed, failed, total_bytes)
}

/// Load and parse a checksums file (one `MD5  filename` per line).
fn load_checksums(path: &std::path::Path) -> Result<std::collections::HashMap<String, String>> {
    let content = std::fs::read_to_string(path)
        .context(format!("failed to read checksums file: {}", path.display()))?;
    Ok(ia_core::upload::checksum::parse_checksums(&content))
}

/// Parse a list of `KEY:VALUE` strings into `(String, String)` pairs.
///
/// Splits on the first `:` — values may contain additional colons.
fn parse_key_values(items: &[String]) -> Result<Vec<(String, String)>> {
    items
        .iter()
        .map(|s| {
            let (key, value) = s
                .split_once(':')
                .ok_or_else(|| anyhow::anyhow!("invalid KEY:VALUE format: {s}"))?;
            Ok((key.to_string(), value.to_string()))
        })
        .collect()
}

/// The library's multipart setting for `--multipart` / `--no-multipart`
/// (clap refuses both together).
fn multipart_setting(args: &UploadArgs) -> Multipart {
    if args.no_multipart {
        Multipart::Never
    } else {
        args.multipart.unwrap_or_default()
    }
}

/// The argument right after a `--multipart` written with no value (not
/// `--multipart=...`), before any `--`: where a detached value would be.
fn argument_after_bare_multipart() -> Option<String> {
    let args: Vec<_> = std::env::args_os().take_while(|a| a != "--").collect();
    args.windows(2)
        .find(|w| w[0] == "--multipart")
        .and_then(|w| w[1].to_str().map(str::to_owned))
}

/// The refusal for a `--multipart` value written without `=`
/// (`--multipart 500M`), which clap reads as bare `--multipart` followed by
/// a positional: the item identifier when the flag stands before it, or a
/// file after it. `after_bare` is the argument right after a bare
/// `--multipart`; the refusal is for that argument only, when it parses as
/// a `--multipart` value and was read as the identifier or as a file that
/// does not exist. Otherwise `None`.
fn detached_multipart_value(
    after_bare: Option<&str>,
    identifier: Option<&str>,
    files: &[PathBuf],
) -> Option<String> {
    let value = after_bare.filter(|v| parse_multipart(v).is_ok())?;
    if identifier == Some(value) {
        return Some(format!(
            "'{value}' was read as the item identifier: a --multipart value must be attached \
             with '=' (--multipart={value}); to upload to an item named '{value}' with every \
             file sent as multipart, write --multipart=on {value} ..."
        ));
    }
    let as_file = files
        .iter()
        .any(|f| f.to_str() == Some(value) && !f.exists());
    as_file.then(|| {
        format!(
            "no such file: {value}; a --multipart value must be attached with '=': \
             --multipart={value}"
        )
    })
}

/// `--multipart` and `--no-multipart` as given before (`outer_*`) and after
/// (`inner_*`) the deprecated `import` subcommand name, as one setting.
/// clap checks each position on its own; across them, the two flags
/// together, or either flag twice, are refused as clap refuses them in one
/// position.
fn import_multipart_flags(
    outer_multipart: Option<Multipart>,
    outer_no_multipart: bool,
    inner_multipart: Option<Multipart>,
    inner_no_multipart: bool,
) -> std::result::Result<(Option<Multipart>, bool), String> {
    let multipart = outer_multipart.is_some() || inner_multipart.is_some();
    let no_multipart = outer_no_multipart || inner_no_multipart;
    if multipart && no_multipart {
        return Err(
            "the argument '--no-multipart' cannot be used with '--multipart' \
                    (one is given before 'import', the other after it)"
                .into(),
        );
    }
    if outer_multipart.is_some() && inner_multipart.is_some() {
        return Err("the argument '--multipart' cannot be used multiple times \
                    (it is given both before and after 'import')"
            .into());
    }
    if outer_no_multipart && inner_no_multipart {
        return Err(
            "the argument '--no-multipart' cannot be used multiple times \
                    (it is given both before and after 'import')"
                .into(),
        );
    }
    Ok((inner_multipart.or(outer_multipart), no_multipart))
}

/// Parse a `--multipart` value: `auto`, `on`, `off`, or a cutoff in bytes
/// (a whole number, or one followed by K, M or G for powers of 1024).
fn parse_multipart(s: &str) -> std::result::Result<Multipart, String> {
    const ACCEPTED: &str = "expected auto, on, off, or a size above which a file is sent as \
        multipart: a whole number of bytes, or a whole number followed by K, M or G for powers \
        of 1024 (for example --multipart=500M)";
    match s {
        "auto" => Ok(Multipart::Auto),
        "on" => Ok(Multipart::Always),
        "off" => Ok(Multipart::Never),
        // Exact values only: no spaces around a size either.
        _ if s.trim() != s => Err(format!("`{s}` is not a --multipart value: {ACCEPTED}")),
        _ => match super::rate::parse_bytes(s) {
            Some(0) => Err(format!(
                "a cutoff of 0 would send every file as multipart; use --multipart=on for that \
                 ({ACCEPTED})"
            )),
            Some(cutoff) => Ok(Multipart::Above(cutoff)),
            None => Err(format!("`{s}` is not a --multipart value: {ACCEPTED}")),
        },
    }
}

/// Refuse `--size-hint` together with a `--header` that sets
/// x-archive-size-hint: two values for one header, as `--size-hint` with
/// `--no-size-hint` is two answers to one question.
fn check_size_hint_header(size_hint: Option<u64>, headers: &[(String, String)]) -> Result<()> {
    if size_hint.is_some()
        && headers
            .iter()
            .any(|(k, _)| k.eq_ignore_ascii_case("x-archive-size-hint"))
    {
        bail!("--size-hint and --header x-archive-size-hint both set the size hint; give one");
    }
    Ok(())
}

/// Handle stdin ('-') as a file argument.
///
/// If any file path is `-`, reads stdin into a temp file and substitutes it.
/// Returns the list of real file paths and optionally the temp file handle
/// (to keep it alive until upload completes).
fn handle_stdin_files(
    files: &[PathBuf],
    remote_name: Option<&str>,
) -> Result<(Vec<PathBuf>, Option<tempfile::NamedTempFile>)> {
    let has_stdin = files.iter().any(|f| f.as_os_str() == "-");
    if !has_stdin {
        return Ok((files.to_vec(), None));
    }

    if remote_name.is_none() {
        bail!("--remote-name is required when reading from stdin (-)");
    }

    if std::io::stdin().is_terminal() {
        bail!("stdin is a terminal — pipe data or use a file path instead of '-'");
    }

    let mut temp = tempfile::NamedTempFile::new().context("failed to create temp file")?;
    std::io::copy(&mut std::io::stdin().lock(), &mut temp).context("failed to read from stdin")?;

    let real_files: Vec<PathBuf> = files
        .iter()
        .map(|f| {
            if f.as_os_str() == "-" {
                temp.path().to_path_buf()
            } else {
                f.clone()
            }
        })
        .collect();

    Ok((real_files, Some(temp)))
}

/// Print a human-readable result line for a single file upload.
fn print_result_line(r: &UploadResult) {
    match &r.status {
        UploadStatus::Uploaded => {
            eprintln!(
                " {} {}/{} ({}, {:.1}s)",
                style("✓").green(),
                r.identifier,
                r.key,
                crate::output::format_bytes(r.bytes),
                r.elapsed_ms as f64 / 1000.0,
            );
        }
        UploadStatus::Skipped => {
            eprintln!(
                " {} {}/{} (skipped, already exists)",
                style("–").dim(),
                r.identifier,
                r.key,
            );
        }
        UploadStatus::Resumed => {
            eprintln!(
                " {} {}/{} (resumed, already uploaded)",
                style("–").dim(),
                r.identifier,
                r.key,
            );
        }
        UploadStatus::Failed(msg) => {
            eprintln!(" {} {}/{}: {}", style("✗").red(), r.identifier, r.key, msg,);
        }
        UploadStatus::DryRun => {
            eprintln!(
                " {} {}/{} (dry run, {})",
                style("⊘").dim(),
                r.identifier,
                r.key,
                crate::output::format_bytes(r.bytes),
            );
        }
        // UploadStatus is #[non_exhaustive]; a status this binary does not
        // know is still reported, by its Debug form.
        other => eprintln!(
            " {} {}/{}: {other:?}",
            style("?").yellow(),
            r.identifier,
            r.key
        ),
    }
}

/// Write an upload result to the joblog.
pub(crate) fn write_upload_result(jl: &JoblogWriter, r: &UploadResult) {
    let entry = JoblogEntry::new("upload", &r.identifier, &r.key);
    let entry = match &r.status {
        UploadStatus::Uploaded => entry.ok(r.bytes, r.elapsed_ms),
        UploadStatus::Skipped => entry.skipped(),
        UploadStatus::Resumed => return, // don't write resumed files to joblog
        UploadStatus::Failed(msg) => entry.error(msg, r.retries as usize),
        UploadStatus::DryRun => entry.skipped(), // dry runs logged as skipped
        // A status this binary does not know is logged as an error, never
        // as ok: a later run must not skip the file on its account.
        other => entry.error(&format!("unrecognized upload status {other:?}"), 0),
    };
    jl.write(&entry);
}

/// Write template rows as TSV.
fn write_template_tsv<W: std::io::Write>(
    rows: &[ia_core::upload::TemplateRow],
    writer: &mut W,
) -> Result<()> {
    writeln!(writer, "{}", TEMPLATE_COLUMNS.join("\t")).context("failed to write TSV header")?;
    for row in rows {
        writeln!(
            writer,
            "{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}",
            row.identifier,
            row.file,
            row.remote_name,
            row.mediatype,
            row.collection,
            row.title,
            row.creator,
            row.date,
            row.description,
            row.subject,
            row.language,
        )
        .context("failed to write TSV row")?;
    }
    Ok(())
}

/// Write template rows as XLSX using rust_xlsxwriter.
fn write_template_xlsx(
    rows: &[ia_core::upload::TemplateRow],
    path: &std::path::Path,
) -> Result<()> {
    use rust_xlsxwriter::{Workbook, XlsxError};

    let mut workbook = Workbook::new();
    let worksheet = workbook.add_worksheet();

    for (col, name) in TEMPLATE_COLUMNS.iter().enumerate() {
        worksheet
            .write_string(0, col as u16, *name)
            .map_err(|e: XlsxError| anyhow::anyhow!("XLSX write error: {e}"))?;
    }

    for (row_idx, row) in rows.iter().enumerate() {
        let r = (row_idx + 1) as u32;
        let fields = [
            &row.identifier,
            &row.file,
            &row.remote_name,
            &row.mediatype,
            &row.collection,
            &row.title,
            &row.creator,
            &row.date,
            &row.description,
            &row.subject,
            &row.language,
        ];
        for (col, val) in fields.iter().enumerate() {
            worksheet
                .write_string(r, col as u16, val.as_str())
                .map_err(|e: XlsxError| anyhow::anyhow!("XLSX write error: {e}"))?;
        }
    }

    workbook
        .save(path)
        .map_err(|e: XlsxError| anyhow::anyhow!("failed to save XLSX: {e}"))?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn import_multipart_flags_count_both_positions() {
        let on = Some(Multipart::Always);
        let five = Some(Multipart::Above(5 << 20));
        assert_eq!(
            import_multipart_flags(None, false, None, false),
            Ok((None, false))
        );
        assert_eq!(
            import_multipart_flags(five, false, None, false),
            Ok((five, false))
        );
        assert_eq!(
            import_multipart_flags(None, false, five, false),
            Ok((five, false))
        );
        assert_eq!(
            import_multipart_flags(None, true, None, false),
            Ok((None, true))
        );
        assert_eq!(
            import_multipart_flags(None, false, None, true),
            Ok((None, true))
        );
        for (om, on_, im, in_) in [
            (None, true, on, false),
            (on, false, None, true),
            (five, false, on, false),
            (None, true, None, true),
        ] {
            let err = import_multipart_flags(om, on_, im, in_).unwrap_err();
            assert!(err.contains("cannot be used"), "{err}");
        }
    }

    #[test]
    fn a_detached_multipart_value_is_refused_only_after_bare_multipart() {
        let named = [PathBuf::from("500M")];
        // Identifier position: --multipart 500M two.bin
        let msg = detached_multipart_value(Some("500M"), Some("500M"), &[]).unwrap();
        assert!(msg.contains("--multipart=500M"), "{msg}");
        assert!(msg.contains("--multipart=on 500M"), "{msg}");
        // File position: my-item --multipart 500M (no such file)
        let msg = detached_multipart_value(Some("500M"), Some("my-item"), &named).unwrap();
        assert!(msg.contains("no such file: 500M"), "{msg}");
        assert!(msg.contains("--multipart=500M"), "{msg}");
        // The argument after bare --multipart is an ordinary name.
        assert!(detached_multipart_value(Some("my-item"), Some("my-item"), &[]).is_none());
        // --multipart=on 500M ..., or my-item 500M --multipart: nothing detached.
        assert!(detached_multipart_value(None, Some("500M"), &named).is_none());
        assert!(detached_multipart_value(None, Some("my-item"), &named).is_none());
    }

    #[test]
    fn parse_multipart_maps_each_value() {
        assert_eq!(parse_multipart("auto"), Ok(Multipart::Auto));
        assert_eq!(parse_multipart("on"), Ok(Multipart::Always));
        assert_eq!(parse_multipart("off"), Ok(Multipart::Never));
        assert_eq!(parse_multipart("1"), Ok(Multipart::Above(1)));
        assert_eq!(parse_multipart("500M"), Ok(Multipart::Above(500 << 20)));
        assert_eq!(parse_multipart("2g"), Ok(Multipart::Above(2 << 30)));
        for bad in [
            "0",
            "",
            " 5M",
            "5M ",
            " on",
            "Auto",
            "1.5G",
            "10MB",
            "-1",
            "18446744073709551616",
            "18446744073709551615G",
            "17179869184G",
        ] {
            assert!(parse_multipart(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn parse_key_values_basic() {
        let items = vec!["title:My Book".to_string(), "mediatype:texts".to_string()];
        let result = parse_key_values(&items).unwrap();
        assert_eq!(
            result,
            vec![
                ("title".to_string(), "My Book".to_string()),
                ("mediatype".to_string(), "texts".to_string()),
            ]
        );
    }

    #[test]
    fn parse_key_values_with_colon_in_value() {
        let items = vec!["description:foo:bar:baz".to_string()];
        let result = parse_key_values(&items).unwrap();
        assert_eq!(
            result,
            vec![("description".to_string(), "foo:bar:baz".to_string()),]
        );
    }

    #[test]
    fn parse_key_values_empty() {
        let items: Vec<String> = vec![];
        let result = parse_key_values(&items).unwrap();
        assert!(result.is_empty());
    }

    #[test]
    fn parse_key_values_invalid() {
        let items = vec!["no-colon-here".to_string()];
        let result = parse_key_values(&items);
        assert!(result.is_err());
    }

    #[test]
    fn print_result_line_uploaded() {
        // Smoke test — just ensure it doesn't panic
        let r = UploadResult {
            identifier: "test-item".into(),
            key: "file.pdf".into(),
            status: UploadStatus::Uploaded,
            bytes: 1024,
            md5: Some("abc123".into()),
            elapsed_ms: 500,
            retries: 0,
        };
        print_result_line(&r);
    }

    #[test]
    fn print_result_line_skipped() {
        let r = UploadResult {
            identifier: "test-item".into(),
            key: "file.pdf".into(),
            status: UploadStatus::Skipped,
            bytes: 0,
            md5: None,
            elapsed_ms: 0,
            retries: 0,
        };
        print_result_line(&r);
    }

    #[test]
    fn print_result_line_failed() {
        let r = UploadResult {
            identifier: "test-item".into(),
            key: "file.pdf".into(),
            status: UploadStatus::Failed("connection reset".into()),
            bytes: 0,
            md5: None,
            elapsed_ms: 0,
            retries: 3,
        };
        print_result_line(&r);
    }

    #[test]
    fn print_result_line_dry_run() {
        let r = UploadResult {
            identifier: "test-item".into(),
            key: "file.pdf".into(),
            status: UploadStatus::DryRun,
            bytes: 4096,
            md5: None,
            elapsed_ms: 0,
            retries: 0,
        };
        print_result_line(&r);
    }

    #[test]
    fn handle_stdin_files_no_stdin() {
        let files = vec![PathBuf::from("/tmp/file.txt")];
        let (result, temp) = handle_stdin_files(&files, None).unwrap();
        assert_eq!(result, files);
        assert!(temp.is_none());
    }

    #[test]
    fn handle_stdin_files_requires_remote_name() {
        let files = vec![PathBuf::from("-")];
        let result = handle_stdin_files(&files, None);
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("--remote-name"));
    }

    #[test]
    fn write_upload_result_to_joblog() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("test.jsonl");
        let jl = JoblogWriter::open(&path).unwrap();

        let r = UploadResult {
            identifier: "test-item".into(),
            key: "file.pdf".into(),
            status: UploadStatus::Uploaded,
            bytes: 1024,
            md5: Some("abc123".into()),
            elapsed_ms: 500,
            retries: 0,
        };
        write_upload_result(&jl, &r);

        let content = std::fs::read_to_string(&path).unwrap();
        assert!(content.contains("\"op\":\"upload\""));
        assert!(content.contains("\"item\":\"test-item\""));
        assert!(content.contains("\"status\":\"ok\""));
    }

    #[test]
    fn write_upload_result_failed() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("test.jsonl");
        let jl = JoblogWriter::open(&path).unwrap();

        let r = UploadResult {
            identifier: "test-item".into(),
            key: "file.pdf".into(),
            status: UploadStatus::Failed("timeout".into()),
            bytes: 0,
            md5: None,
            elapsed_ms: 0,
            retries: 3,
        };
        write_upload_result(&jl, &r);

        let content = std::fs::read_to_string(&path).unwrap();
        assert!(content.contains("\"status\":\"error\""));
        assert!(content.contains("\"error\":\"timeout\""));
    }

    #[test]
    fn output_results_json_failed_uses_error_convention() {
        let results = vec![UploadResult {
            identifier: "test-item".into(),
            key: "file.pdf".into(),
            status: UploadStatus::Failed("connection reset".into()),
            bytes: 0,
            md5: None,
            elapsed_ms: 0,
            retries: 0,
        }];

        // output_results writes to stdout/stderr — just verify it doesn't panic
        // and returns had_failure = true
        let had_failure = output_results(&results, true, 0, None).unwrap();
        assert!(had_failure);
    }

    #[test]
    fn output_results_json_success_goes_to_stdout() {
        let results = vec![UploadResult {
            identifier: "test-item".into(),
            key: "file.pdf".into(),
            status: UploadStatus::Uploaded,
            bytes: 1024,
            md5: Some("abc123".into()),
            elapsed_ms: 500,
            retries: 0,
        }];

        let had_failure = output_results(&results, true, 0, None).unwrap();
        assert!(!had_failure);
    }
}
