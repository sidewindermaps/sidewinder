//! `sidewinder clients` and `usage`: offline administration. Credentials are
//! never accepted on the command line.
use anyhow::{Context, Result, ensure};
use clap::Subcommand;
use sidewinder_server::{
    clients::{Plan, Store, StoreLock, hash, new_key},
    origins, usage,
};
use std::path::{Path, PathBuf};

#[derive(Subcommand)]
pub enum Command {
    /// Create an empty store with the four default plans; refuses to overwrite.
    Init,
    /// Hash SIDEWINDER_API_KEYS from a server environment file.
    ImportEnv {
        /// Stable client identifier.
        #[arg(long)]
        client: String,
        /// Plan identifier to assign.
        #[arg(long)]
        plan: String,
        /// Path to environment file containing `SIDEWINDER_API_KEYS=...`.
        #[arg(long)]
        env: PathBuf,
    },
    /// Restore a validated store through the same owner/mode-preserving write.
    Restore {
        /// Path to backup `clients.json` to restore from.
        #[arg(long)]
        from: PathBuf,
    },
    /// Register a new client in the store.
    Add {
        /// Stable client identifier.
        #[arg(long)]
        client: String,
        /// Human-readable display name.
        #[arg(long)]
        name: String,
        /// Plan identifier to assign.
        #[arg(long)]
        plan: String,
    },
    /// Print one new key on stdout, only after saving its hash.
    /// Pass repeatable --origin to make a browser key limited to those origins.
    AddKey {
        /// Client identifier that will own the new key.
        #[arg(long)]
        client: String,
        /// Allowed browser origin (repeatable; omit for a server key).
        #[arg(long = "origin")]
        origins: Vec<String>,
    },
    /// Replace a key's allowed browser origins (omit --origin to make it a server key).
    SetOrigins {
        /// Client identifier owning the key.
        #[arg(long)]
        client: String,
        /// Key hash prefix or id to update.
        #[arg(long)]
        key: String,
        /// Allowed browser origin (repeatable; omit for a server key).
        #[arg(long = "origin")]
        origins: Vec<String>,
    },
    /// Revoke an existing API key.
    Revoke {
        /// Client identifier owning the key.
        #[arg(long)]
        client: String,
        /// Key hash prefix or id to revoke.
        #[arg(long)]
        key: String,
    },
    /// Add or update a non-internal plan and export its limits.
    SetPlan {
        /// Plan identifier (lowercase ASCII, digits, `_`, `-`).
        #[arg(long)]
        plan: String,
        /// Sustained requests-per-second rate limit.
        #[arg(long)]
        requests_per_second: u32,
        /// Token-bucket burst allowance.
        #[arg(long)]
        burst: u32,
        /// UTC daily request quota.
        #[arg(long)]
        daily_requests: u64,
        /// Maximum simultaneous in-flight requests.
        #[arg(long)]
        concurrent: u32,
    },
    /// List plans and clients in the store.
    List,
    /// Validate the store file without modifying it.
    Check,
}

#[derive(clap::Args)]
pub struct Args {
    /// The client store, a clients.json. Required: the
    /// binary assumes no server layout.
    #[arg(long, global = true)]
    file: Option<PathBuf>,
    #[command(subcommand)]
    command: Command,
}

pub fn run(args: Args) -> Result<()> {
    let Args { file, command } = args;
    let file = file.context("--file is required: the client store (a clients.json)")?;
    edit(&file, command)
}

fn edit(path: &Path, command: Command) -> Result<()> {
    if matches!(command, Command::List | Command::Check) {
        let store = Store::read(path)?;
        if matches!(command, Command::List) {
            for (name, plan) in &store.plans {
                println!("PLAN\t{name}\t{}", serde_json::to_string(plan)?);
            }
            print!("{}", store.listing());
        }
        return Ok(());
    }
    let _lock = StoreLock::acquire(path)?;
    if matches!(command, Command::Init) {
        ensure!(!path.try_exists()?, "Client store already exists");
        return save(path, &Store::defaults());
    }
    if let Command::Restore { from } = command {
        return save(path, &Store::read(&from)?);
    }
    let mut store = Store::read(path)?;
    let mut issued = None;
    match command {
        Command::ImportEnv { client, plan, env } => store.import_env(&client, &plan, &env)?,
        Command::Add { client, name, plan } => store.add(client, name, plan)?,
        Command::AddKey { client, origins } => {
            let normalized: Vec<String> = origins
                .iter()
                .map(|o| origins::normalize_allowed(o).map_err(|e| anyhow::anyhow!("{e}")))
                .collect::<Result<_>>()?;
            let key = new_key()?;
            store.add_hash_with_origins(&client, hash(&key), normalized)?;
            issued = Some(key);
        }
        Command::SetOrigins { client, key, origins } => {
            let normalized: Vec<String> = origins
                .iter()
                .map(|o| origins::normalize_allowed(o).map_err(|e| anyhow::anyhow!("{e}")))
                .collect::<Result<_>>()?;
            store.set_origins(&client, &key, normalized)?;
        }
        Command::SetPlan {
            plan,
            requests_per_second,
            burst,
            daily_requests,
            concurrent,
        } => {
            ensure!(
                plan != "internal" && store.plans.get(&plan).is_none_or(|p| !p.internal),
                "Cannot change an internal plan"
            );
            ensure!(
                !plan.is_empty() && plan.len() <= 32 && plan.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"_-".contains(&b)),
                "Invalid plan id"
            );
            // What set-plan doesn't set, it keeps: driving, and a monthly limit.
            let driving = store.plans.get(&plan).is_some_and(|p| p.driving);
            let monthly_requests = store.plans.get(&plan).and_then(|p| p.monthly_requests);
            store.plans.insert(
                plan,
                Plan {
                    requests_per_second: Some(requests_per_second),
                    burst: Some(burst),
                    daily_requests: Some(daily_requests),
                    monthly_requests,
                    concurrent: Some(concurrent),
                    internal: false,
                    driving,
                    over_monthly: None,
                },
            );
        }
        Command::Revoke { client, key } => store.revoke(&client, &key)?,
        _ => unreachable!(),
    }
    save(path, &store)?;
    if let Some(key) = issued {
        println!("{key}");
    }
    Ok(())
}
// All atomic replacements are covered by run's single edit lock.
fn save(path: &Path, store: &Store) -> Result<()> {
    store.write(path)?;
    store.write_last_good(path)?;
    store.write_plans(path)
}
pub fn usage_dir() -> Option<PathBuf> {
    std::env::var_os("STATE_DIRECTORY").map(|p| PathBuf::from(p).join("usage"))
}
pub fn usage(dir: Option<PathBuf>, day: Option<String>) -> Result<()> {
    let dir = dir.or_else(usage_dir).unwrap_or_else(|| PathBuf::from("/var/lib/sidewinder/usage"));
    let day = day.unwrap_or_else(usage::today);
    print!("{}", usage::Daily::read(&dir, &day)?.summary());
    // The month to that day, from its day files: what a monthly limit counts.
    // A bad day file elsewhere in the month leaves the day's table as it was.
    match usage::month_totals(&dir, &day) {
        Ok(totals) => {
            println!("\nMONTH {} TO {day}\nCLIENT\tADMITTED", &day[..7]);
            for (client, admitted) in totals {
                println!("{client}\t{admitted}");
            }
        }
        Err(e) => println!("\nMONTH {} TO {day}: unavailable ({e:#})", &day[..7]),
    }
    Ok(())
}
