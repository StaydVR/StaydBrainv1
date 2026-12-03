//! Drives the public library API with a fixed clock for differential fixtures.
use jiff::Timestamp;
use serde_json::{Value, json};
use staydbrain_core::{
    Brain, Error, RepairPolicy, Result, Runtime,
    dream::run_dream,
    next_run, repair_easy, run_nightly,
    wire::{self, Profile},
};
use std::{path::Path, process::ExitCode, sync::Arc};
use uuid::Uuid;

struct Fixed(Timestamp);
impl Runtime for Fixed {
    fn now(&self) -> Timestamp {
        self.0
    }
    fn new_id(&self) -> Uuid {
        Uuid::new_v4()
    }
}

fn run(args: &[String]) -> Result<Value> {
    let [root, now, operation, policy] = args else {
        return Err(Error::validation(
            "expected root, instant, operation, policy",
        ));
    };
    let now: Timestamp = now
        .parse()
        .map_err(|_| Error::validation("invalid fixture instant"))?;
    let brain = Brain::new(Path::new(root))?.with_runtime(Arc::new(Fixed(now)));
    let policy = match policy.as_str() {
        "standalone" => RepairPolicy::Standalone,
        "tag-gated" => RepairPolicy::TagGated,
        _ => return Err(Error::validation("invalid fixture repair policy")),
    };
    match operation.as_str() {
        "rebuild" => brain.rebuild(),
        "dream" => run_dream(&brain, true),
        "nightly" => run_nightly(&brain, &[], None, policy),
        "repair" => repair_easy(&brain, &[], policy),
        "schedule" => {
            let config = brain.config()?;
            Ok(json!({
                "local_day":config.nightly_timezone.to_datetime(now).date().to_string(),
                "next_run":next_run(&config, now)?.strftime("%Y-%m-%dT%H:%M:%S+00:00").to_string()
            }))
        }
        _ => Err(Error::validation("unsupported fixture operation")),
    }
}

fn main() -> ExitCode {
    match run(&std::env::args().skip(1).collect::<Vec<_>>()) {
        Ok(value) => {
            println!("{}", wire::encode(&value, Profile::Pretty));
            ExitCode::SUCCESS
        }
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
