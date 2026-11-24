//! Example consumer of Centeral's application-owned folder engine.
//!
//! Install this as centeralsync-core/examples/application_folder.rs after the
//! application-scope layer is integrated. This source has not been built/run.
//!
//! An existing, normally started Provider is required. This example neither
//! starts nor stops it. Application IDs label cooperative integration namespaces
//! under the current OS user; they are not an OS security sandbox.
//!
//! Usage (quote names and paths containing spaces):
//!   application_folder APP_ID DISPLAY_NAME STORE ENDPOINT EXPECTED_ACCOUNT COMMAND ...
//!
//! Commands:
//!   create MODE NAME LOCAL_FOLDER [GROUP_ID ...]
//!   attach SET_ID MODE NAME LOCAL_FOLDER [GROUP_ID ...]
//!   sync SET_ID
//!   pending
//!   retry PENDING_SET_ID
//!   cancel PENDING_SET_ID
//!   confirm-account PENDING_SET_ID
//!   share active|pending SET_ID GROUP_ID
//!
//! MODE is send-receive, send-only, or receive-only. Create rejects receive-only.
//! Group arguments save explicit sharing intent, not an automatic grant. A setup
//! may remain pending until each selected group is reviewed with `share pending`,
//! followed by an explicit `retry`. No failed or uncertain RPC is retried here.
//! Cancel uses the engine's retained setup snapshot and keeps folder bytes; it
//! does not delete remote resources or undo an already completed sharing grant.
use centeral_sdk::{Client, Endpoint};
use centeralsync_core::{
    ApplicationScope, PendingSyncCreation, SyncEngine, SyncMode, SyncSet, SyncSharingReview,
};
use std::error::Error;
use std::io::{self, Write};
use std::path::PathBuf;

type ExampleResult<T> = Result<T, Box<dyn Error + Send + Sync>>;

const USAGE: &str = "usage: application_folder APP_ID DISPLAY_NAME STORE ENDPOINT EXPECTED_ACCOUNT COMMAND ...\ncommands: create MODE NAME FOLDER [GROUP ...] | attach SET_ID MODE NAME FOLDER [GROUP ...] | sync SET_ID | pending | retry SET_ID | cancel SET_ID | confirm-account SET_ID | share active|pending SET_ID GROUP_ID";

fn invalid(message: impl Into<String>) -> Box<dyn Error + Send + Sync> {
    Box::new(io::Error::new(io::ErrorKind::InvalidInput, message.into()))
}

fn mode(value: &str) -> ExampleResult<SyncMode> {
    match value {
        "send-receive" => Ok(SyncMode::SendReceive),
        "send-only" => Ok(SyncMode::SendOnly),
        "receive-only" => Ok(SyncMode::ReceiveOnly),
        _ => Err(invalid(
            "MODE must be send-receive, send-only, or receive-only",
        )),
    }
}

enum Command {
    Create {
        mode: SyncMode,
        name: String,
        folder: PathBuf,
        groups: Vec<String>,
    },
    Attach {
        id: String,
        mode: SyncMode,
        name: String,
        folder: PathBuf,
        groups: Vec<String>,
    },
    Sync(String),
    Pending,
    Retry(String),
    Cancel(String),
    Confirm(String),
    Share {
        pending: bool,
        id: String,
        group: String,
    },
}

fn command(args: &[String]) -> ExampleResult<Command> {
    match args.first().map(String::as_str) {
        Some("create") if args.len() >= 4 => {
            let selected_mode = mode(&args[1])?;
            if selected_mode == SyncMode::ReceiveOnly {
                return Err(invalid(
                    "Receive-only mode must attach an explicitly selected existing space",
                ));
            }
            Ok(Command::Create {
                mode: selected_mode,
                name: args[2].clone(),
                folder: args[3].clone().into(),
                groups: args[4..].to_vec(),
            })
        }
        Some("attach") if args.len() >= 5 => Ok(Command::Attach {
            id: args[1].clone(),
            mode: mode(&args[2])?,
            name: args[3].clone(),
            folder: args[4].clone().into(),
            groups: args[5..].to_vec(),
        }),
        Some("sync") if args.len() == 2 => Ok(Command::Sync(args[1].clone())),
        Some("pending") if args.len() == 1 => Ok(Command::Pending),
        Some("retry") if args.len() == 2 => Ok(Command::Retry(args[1].clone())),
        Some("cancel") if args.len() == 2 => Ok(Command::Cancel(args[1].clone())),
        Some("confirm-account") if args.len() == 2 => Ok(Command::Confirm(args[1].clone())),
        Some("share") if args.len() == 4 && matches!(args[1].as_str(), "active" | "pending") => {
            Ok(Command::Share {
                pending: args[1] == "pending",
                id: args[2].clone(),
                group: args[3].clone(),
            })
        }
        _ => Err(invalid(USAGE)),
    }
}

fn selected_active(engine: &SyncEngine, id: &str, account: &str) -> ExampleResult<SyncSet> {
    let matches = engine
        .sets()
        .iter()
        .filter(|set| set.id == id)
        .collect::<Vec<_>>();
    if matches.len() != 1 {
        return Err(invalid(
            "Select exactly one existing active set ID; no attachment was chosen",
        ));
    }
    let set = matches[0];
    if set.account_id.as_deref() != Some(account) {
        return Err(invalid(
            "Selected attachment does not belong to the explicitly expected account",
        ));
    }
    Ok(set.clone())
}

fn selected_pending(
    engine: &SyncEngine,
    id: &str,
    account: &str,
) -> ExampleResult<PendingSyncCreation> {
    let matches = engine
        .pending_creations()?
        .into_iter()
        .filter(|pending| pending.set.id == id)
        .collect::<Vec<_>>();
    if matches.len() != 1 {
        return Err(invalid(
            "Select exactly one retained pending set ID; no setup was chosen",
        ));
    }
    let pending = matches
        .into_iter()
        .next()
        .expect("exactly one pending setup");
    if pending
        .set
        .account_id
        .as_deref()
        .is_some_and(|owner| owner != account)
    {
        return Err(invalid("Pending setup belongs to a different account"));
    }
    Ok(pending)
}

async fn sync_once(engine: &mut SyncEngine, set: &SyncSet) -> ExampleResult<()> {
    let report = engine.sync_expected(set).await?;
    println!(
        "{}",
        serde_json::json!({"set_id": set.id, "changed_entries": report.changed(), "sync_finished": true})
    );
    Ok(())
}

async fn confirm_sharing(engine: &mut SyncEngine, review: SyncSharingReview) -> ExampleResult<()> {
    let description = review.description();
    // Serialize only public display fields, never the review/client or Endpoint.
    println!(
        "{}",
        serde_json::to_string_pretty(&serde_json::json!({
            "app_id": engine.application_id(),
            "set_id": description.expected_set.id,
            "folder": description.expected_set.local_root,
            "group": description.group.group,
            "resources": description.bundle,
            "pending_setup": review.pending_creation().is_some(),
            "notice": "The listed group members receive access according to their shown roles. No grant has been applied yet."
        }))?
    );
    let expected = format!("share {}", description.group.group.id);
    print!("Type {expected:?} to apply this exact review once; anything else cancels: ");
    io::stdout().flush()?;
    let answer = tokio::task::spawn_blocking(|| -> io::Result<String> {
        let mut answer = String::new();
        io::stdin().read_line(&mut answer)?;
        Ok(answer)
    })
    .await??;
    if answer.trim_end_matches(['\r', '\n']) != expected {
        println!("Sharing cancelled; no grant was sent.");
        return Ok(());
    }
    // The engine revalidates the account, pinned Provider, resource identities,
    // group revision and retained setup. Any error consumes this confirmation.
    engine.apply_sharing(&review).await?;
    println!("Sharing applied. Pending setups remain inactive; choose retry explicitly.");
    Ok(())
}

async fn run() -> ExampleResult<()> {
    let args = std::env::args_os()
        .skip(1)
        .map(|value| {
            value.into_string().map_err(|_| {
                invalid("This example requires UTF-8 arguments; no operation was started")
            })
        })
        .collect::<ExampleResult<Vec<_>>>()?;
    if args.len() < 6 {
        return Err(invalid(USAGE));
    }
    let operation = command(&args[5..])?;
    let scope = ApplicationScope::new(args[0].clone(), args[1].clone())?;
    let store = PathBuf::from(&args[2]);
    let endpoint_path = PathBuf::from(&args[3]);
    let expected_account = &args[4];
    if expected_account.len() != 64
        || !expected_account
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit())
    {
        return Err(invalid(
            "EXPECTED_ACCOUNT must be the explicitly selected 64-character account public key",
        ));
    }
    let endpoint: Endpoint = serde_json::from_slice(&std::fs::read(endpoint_path)?)?;
    // The same immutable Provider generation is used for the initial account check
    // and every engine operation, including after interactive sharing confirmation.
    let client = Client::connect_to_endpoint(scope.app_id(), endpoint.clone()).await?;
    let (actual_account, _) = client.identity().await?;
    if &actual_account != expected_account {
        return Err(invalid(
            "The connected Provider account differs from EXPECTED_ACCOUNT; no store or sync operation was started",
        ));
    }
    let mut engine =
        SyncEngine::open_for_application_with_provider_endpoint(scope, store, endpoint)?;
    match operation {
        Command::Create {
            mode,
            name,
            folder,
            groups,
        } => {
            let set = engine
                .add_set_for_account_with_mode(expected_account, name, folder, groups, mode)
                .await?;
            sync_once(&mut engine, &set).await?;
        }
        Command::Attach {
            id,
            mode,
            name,
            folder,
            groups,
        } => {
            let discovery = engine.discover_for_application().await?;
            if discovery.account_id != *expected_account {
                return Err(invalid(
                    "Discovery account changed; refresh before attaching",
                ));
            }
            let matches = discovery
                .available
                .into_iter()
                .filter(|available| {
                    available.app_id() == engine.application_id()
                        && available.set().id == id
                        && available.set().account_id == *expected_account
                })
                .collect::<Vec<_>>();
            if matches.len() != 1 {
                return Err(invalid(
                    "Selected set ID is unavailable or ambiguous; no other space was chosen",
                ));
            }
            let available = matches.into_iter().next().expect("one selected descriptor");
            let set = engine
                .attach_application_set_for_account_with_mode(
                    &available, name, folder, groups, mode,
                )
                .await?;
            sync_once(&mut engine, &set).await?;
        }
        Command::Sync(id) => {
            let set = selected_active(&engine, &id, expected_account)?;
            sync_once(&mut engine, &set).await?;
        }
        Command::Pending => {
            for pending in engine.pending_creations()? {
                println!(
                    "{}",
                    serde_json::json!({
                        "set_id": pending.set.id, "name": pending.set.name,
                        "folder": pending.set.local_root, "account": pending.set.account_id,
                        "ready_for_sharing": pending.ready_for_sharing(),
                        "requires_account_confirmation": pending.requires_account_confirmation(),
                        "creates_new_space": pending.creates_new_space()
                    })
                );
            }
        }
        Command::Retry(id) => {
            let pending = selected_pending(&engine, &id, expected_account)?;
            if pending.requires_account_confirmation() {
                return Err(invalid(
                    "This offline setup needs the explicit confirm-account command",
                ));
            }
            let set = engine.retry_creation(&pending).await?;
            sync_once(&mut engine, &set).await?;
        }
        Command::Cancel(id) => {
            let pending = selected_pending(&engine, &id, expected_account)?;
            engine.cancel_creation(&pending).await?;
            println!("Pending setup cancelled. Folder bytes and remote resources are kept.");
        }
        Command::Confirm(id) => {
            let pending = selected_pending(&engine, &id, expected_account)?;
            if !pending.requires_account_confirmation() {
                return Err(invalid(
                    "This setup is already account-bound; choose retry instead",
                ));
            }
            let set = engine
                .confirm_pending_creation(&pending, expected_account)
                .await?;
            sync_once(&mut engine, &set).await?;
        }
        Command::Share { pending, id, group } => {
            let review = if pending {
                let selected = selected_pending(&engine, &id, expected_account)?;
                engine.review_pending_sharing(&selected, &group).await?
            } else {
                let selected = selected_active(&engine, &id, expected_account)?;
                engine.review_sharing(&selected, &group).await?
            };
            confirm_sharing(&mut engine, review).await?;
        }
    }
    // Every engine/SDK operation above was awaited. The engine owns no background
    // sync task; releasing these handles is not a claim that Provider has stopped.
    drop(engine);
    drop(client);
    Ok(())
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> std::process::ExitCode {
    if let Err(error) = run().await {
        eprintln!("{error}");
        eprintln!(
            "No automatic retry was attempted. Use pending to inspect retained setup, then explicitly choose retry/cancel or a fresh sharing review."
        );
        return std::process::ExitCode::FAILURE;
    }
    std::process::ExitCode::SUCCESS
}
