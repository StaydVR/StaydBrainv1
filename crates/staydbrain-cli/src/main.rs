use clap::{Parser, Subcommand};
use serde_json::{Value, json};
use staydbrain_core::{
    Brain, CaptureOptions, CaptureStatus, Error, FakeOpsAdapter, RepairPolicy, Result,
    dream::run_dream,
    next_run, run_nightly,
    wire::{self, Profile},
};
use std::{
    io::{self, BufRead, Write},
    path::PathBuf,
    process::ExitCode,
};

#[derive(Parser)]
#[command(
    name = "staydbrain",
    about = "Local, security-first agent memory",
    disable_help_subcommand = true
)]
struct Args {
    #[arg(long, default_value = ".")]
    root: PathBuf,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    Init,
    Schedule,
    Nightly {
        #[arg(long)]
        fake: bool,
    },
    #[command(visible_alias = "capture")]
    Remember {
        title: String,
        content: String,
        #[arg(long = "type", default_value = "note")]
        page_type: String,
        #[arg(long = "tag")]
        tags: Vec<String>,
    },
    #[command(visible_alias = "recall")]
    Search {
        query: String,
        #[arg(long, default_value_t = 10, allow_negative_numbers = true)]
        limit: i64,
    },
    Entity {
        id: String,
    },
    #[command(visible_alias = "brief")]
    Synthesize {
        query: String,
        #[arg(long, default_value_t = 5, allow_negative_numbers = true)]
        limit: i64,
    },
    Forget {
        id: String,
    },
    ContextPack {
        query: String,
        #[arg(long, default_value_t = 8192, allow_negative_numbers = true)]
        max_bytes: i64,
    },
    Delta {
        since: String,
    },
    SourceAdd {
        name: String,
        path: PathBuf,
        #[arg(long,default_value="cache",value_parser=["tracked","cache"])]
        tier: String,
    },
    Ingest {
        source: String,
        path: String,
    },
    Sync {
        #[arg(long)]
        rebuild: bool,
    },
    Rebuild,
    Dream {
        #[arg(long)]
        dry_run: bool,
    },
    Export {
        path: PathBuf,
    },
    Import {
        path: PathBuf,
    },
    Status,
    #[command(visible_alias = "vault-status")]
    Obsidian,
    Doctor,
    Verify,
    QuarantineList,
    CitationVerify {
        citation: String,
    },
    Serve {
        #[arg(long)]
        allow_write: bool,
    },
}

fn size(n: i64) -> usize {
    usize::try_from(n).unwrap_or(0)
}

fn execute(args: Args) -> Result<Option<Value>> {
    if matches!(args.command, Command::Init) {
        return Ok(Some(Brain::init(args.root)?.status()?));
    }
    let brain = Brain::new(args.root)?;
    let output = match args.command {
        Command::Init => unreachable!(),
        Command::Schedule => {
            let config = brain.config()?;
            json!({"time":config.nightly_time.strftime("%H:%M").to_string(),"timezone":config.nightly_timezone_name,
                "next_run":next_run(&config,brain.now())?.strftime("%Y-%m-%dT%H:%M:%S+00:00").to_string()})
        }
        Command::Nightly { fake } => {
            if fake {
                run_nightly(&brain, &[&FakeOpsAdapter], None, RepairPolicy::Standalone)?
            } else {
                run_nightly(&brain, &[], None, RepairPolicy::Standalone)?
            }
        }
        Command::Remember {
            title,
            content,
            page_type,
            tags,
        } => brain.remember(
            &title,
            &content,
            CaptureOptions {
                page_type: &page_type,
                tags: &tags,
                ..Default::default()
            },
        )?,
        Command::Search { query, limit } => json!(brain.search(&query, size(limit))?),
        Command::Entity { id } => brain.entity(&id)?,
        Command::Synthesize { query, limit } => brain.brief(&query, size(limit))?,
        Command::Forget { id } => brain.forget(&id)?,
        Command::ContextPack { query, max_bytes } => brain.context_pack(&query, size(max_bytes))?,
        Command::Delta { since } => brain.delta(&since)?,
        Command::SourceAdd { name, path, tier } => brain.register_source(&name, &path, &tier)?,
        Command::Ingest { source, path } => brain.ingest(&source, &path)?,
        Command::Sync { rebuild } => brain.sync(rebuild)?,
        Command::Rebuild => brain.rebuild()?,
        Command::Dream { dry_run } => run_dream(&brain, dry_run)?,
        Command::Export { path } => brain.export_archive(&path)?,
        Command::Import { path } => brain.import_archive(&path)?,
        Command::Status => brain.status()?,
        Command::Obsidian => brain.obsidian_status(),
        Command::Doctor | Command::Verify => brain.doctor(),
        Command::QuarantineList => brain.quarantine_list()?,
        Command::CitationVerify { citation } => brain.verify_citation(
            &serde_json::from_str(&citation)
                .map_err(|_| Error::new("AgentBrainError", "citation must be valid JSON"))?,
        )?,
        Command::Serve { allow_write } => {
            server(brain, allow_write)?;
            return Ok(None);
        }
    };
    Ok(Some(output))
}

fn field_string(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        Value::Null => "None".into(),
        Value::Bool(v) => if *v { "True" } else { "False" }.into(),
        _ => value.to_string(),
    }
}

fn text(args: &Value, key: &str, default: &str) -> String {
    args.get(key)
        .map_or_else(|| default.to_owned(), field_string)
}

fn integer(args: &Value, key: &str, default: usize) -> Result<usize> {
    let Some(value) = args.get(key) else {
        return Ok(default);
    };
    if let Some(number) = value.as_i64().or_else(|| value.as_f64().map(|n| n as i64)) {
        return Ok(size(number));
    }
    if let Some(boolean) = value.as_bool() {
        return Ok(usize::from(boolean));
    }
    if let Some(string) = value.as_str() {
        return string
            .trim()
            .parse()
            .map(size)
            .map_err(|_| Error::new("ValueError", "invalid integer argument"));
    }
    Err(Error::new("TypeError", "invalid integer argument"))
}

fn tags(args: &Value) -> Result<Vec<String>> {
    match args.get("tags") {
        None => Ok(Vec::new()),
        Some(Value::Array(tags)) => Ok(tags.iter().map(field_string).collect()),
        Some(Value::String(tags)) => Ok(tags.chars().map(|c| c.to_string()).collect()),
        _ => Err(Error::new("TypeError", "tags must be iterable")),
    }
}

fn dispatch(brain: &Brain, request: &Value, allow_write: bool) -> Result<Value> {
    if !request.is_object() {
        return Err(Error::new(
            "AgentBrainError",
            "request must be a JSON object",
        ));
    }
    let empty = json!({});
    let args = request.get("args").unwrap_or(&empty);
    if !args.is_object() {
        return Err(Error::new(
            "AgentBrainError",
            "unsupported verb or arguments",
        ));
    }
    let verb = request["verb"].as_str().unwrap_or("");
    if matches!(verb, "remember" | "capture-pending-review") && !allow_write {
        return Err(Error::new(
            "AgentBrainError",
            "write verb disabled; restart serve with explicit --allow-write capability",
        ));
    }
    // A writable session still uses a read-only connection for read verbs.
    let read = brain.clone().read_only();
    match verb {
        "recall" => Ok(json!(
            read.recall(&text(args, "query", ""), integer(args, "limit", 10)?)?
        )),
        "entity" => read.entity(&text(args, "id", "")),
        "synthesize" => read.brief(&text(args, "query", ""), integer(args, "limit", 5)?),
        "context-pack" => {
            read.context_pack(&text(args, "query", ""), integer(args, "max_bytes", 8192)?)
        }
        "delta" => read.delta(&text(args, "since", "")),
        "status" => read.status(),
        "citation-verify" => read.verify_citation(&args["citation"]),
        "remember" => brain.remember(
            &text(args, "title", ""),
            &text(args, "content", ""),
            CaptureOptions {
                page_type: &text(args, "type", "note"),
                tags: &tags(args)?,
                ..Default::default()
            },
        ),
        "capture-pending-review" => {
            let fields = args.as_object().unwrap();
            if fields
                .keys()
                .any(|key| !matches!(key.as_str(), "title" | "content" | "tags"))
                || !args["title"].is_string()
                || !args["content"].is_string()
                || args.get("tags").is_some_and(|v| {
                    v.as_array()
                        .is_none_or(|items| items.iter().any(|t| !t.is_string()))
                })
            {
                return Err(Error::validation(
                    "invalid pending review capture arguments",
                ));
            }
            brain.remember(
                args["title"].as_str().unwrap(),
                args["content"].as_str().unwrap(),
                CaptureOptions {
                    tags: &tags(args)?,
                    source: "direct_user_statement",
                    status: CaptureStatus::PendingReview,
                    ..Default::default()
                },
            )
        }
        _ => Err(Error::new(
            "AgentBrainError",
            "unsupported verb or arguments",
        )),
    }
}

fn server(brain: Brain, allow_write: bool) -> Result<()> {
    const MAX_REQUEST: usize = 1024 * 1024;
    let mut stdin = io::stdin().lock();
    let mut stdout = io::stdout().lock();
    let mut line = Vec::new();
    loop {
        line.clear();
        let mut oversized = false;
        loop {
            let available = stdin.fill_buf()?;
            if available.is_empty() {
                break;
            }
            let end = available.iter().position(|&b| b == b'\n');
            let consumed = end.map_or(available.len(), |i| i + 1);
            if !oversized && line.len() + consumed <= MAX_REQUEST {
                line.extend_from_slice(&available[..consumed]);
            } else {
                oversized = true;
            }
            stdin.consume(consumed);
            if end.is_some() {
                break;
            }
        }
        if line.is_empty() && !oversized {
            break;
        }
        let parsed: std::result::Result<Value, _> = serde_json::from_slice(&line);
        let (id, result) = if oversized {
            (Value::Null, Err(Error::validation("request is too large")))
        } else {
            match parsed {
                Ok(request) => (
                    request["id"].clone(),
                    dispatch(&brain, &request, allow_write),
                ),
                Err(error) => (Value::Null, Err(json_decode_error(&line, error))),
            }
        };
        let response = match result {
            Ok(result) => json!({"id":id,"ok":true,"result":result}),
            Err(error) => {
                json!({"id":id,"ok":false,"error":{"type":error.kind,"message":error.message}})
            }
        };
        writeln!(stdout, "{}", wire::encode(&response, Profile::Line))?;
        stdout.flush()?;
    }
    Ok(())
}

fn json_decode_error(line: &[u8], error: serde_json::Error) -> Error {
    // Map parser diagnostics to the public JSONL error vocabulary without echoing input.
    let raw = error.to_string();
    let message =
        if raw.starts_with("key must be a string") || (error.is_eof() && line.starts_with(b"{")) {
            "Expecting property name enclosed in double quotes"
        } else if raw.starts_with("trailing characters") {
            "Extra data"
        } else if raw.starts_with("expected `:`") {
            "Expecting ':' delimiter"
        } else if raw.starts_with("expected `,`") {
            "Expecting ',' delimiter"
        } else {
            "Expecting value"
        };
    let row = error.line().max(1);
    let eof_newline = error.is_eof() && line.ends_with(b"\n");
    let row = row + usize::from(eof_newline);
    let byte_column = if eof_newline {
        0
    } else {
        error.column().saturating_sub(usize::from(!error.is_eof()))
    };
    let mut lines = line.split_inclusive(|&b| b == b'\n');
    let prefix: usize = lines
        .by_ref()
        .take(row - 1)
        .map(|s| String::from_utf8_lossy(s).chars().count())
        .sum();
    let row_bytes = lines.next().unwrap_or_default();
    let mut byte_column = byte_column.min(row_bytes.len());
    if raw.starts_with("expected ident") {
        while byte_column > 0 && row_bytes[byte_column - 1].is_ascii_alphabetic() {
            byte_column -= 1;
        }
    }
    let column = String::from_utf8_lossy(&row_bytes[..byte_column])
        .chars()
        .count();
    Error::new(
        "JSONDecodeError",
        format!(
            "{message}: line {row} column {} (char {})",
            column + 1,
            prefix + column
        ),
    )
}

fn main() -> ExitCode {
    let args = Args::parse();
    let doctor = matches!(args.command, Command::Doctor | Command::Verify);
    match execute(args) {
        Ok(Some(result)) => {
            println!("{}", wire::encode(&result, Profile::Pretty));
            ExitCode::from(u8::from(doctor && result["ok"] != true))
        }
        Ok(None) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!(
                "{}",
                wire::encode(
                    &json!({"ok":false,"error":{"type":error.kind,"message":error.message}}),
                    Profile::Line
                )
            );
            ExitCode::from(2)
        }
    }
}
