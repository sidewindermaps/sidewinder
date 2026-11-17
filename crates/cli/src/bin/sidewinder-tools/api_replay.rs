//! `api-replay`: the server's routing handler over JSON lines, without a socket.
use anyhow::Result;
use serde_json::json;
use sidewinder_cli::maps::server_app;
use sidewinder_server as serve;
use std::io::{BufRead, Write};
use std::path::PathBuf;
use std::time::Instant;

#[derive(clap::Args)]
pub struct Args {
    #[arg(long, required = true)]
    graph: Vec<PathBuf>,
    #[arg(long)]
    lazy_weights: bool,
    /// As `serve --no-hierarchy`.
    #[arg(long)]
    no_hierarchy: bool,
}

pub fn run(args: Args) -> Result<()> {
    let Args {
        graph,
        lazy_weights,
        no_hierarchy,
    } = args;
    let started = Instant::now();
    let app = server_app(&graph, lazy_weights, !no_hierarchy)?;
    app.warm();
    println!("{}", json!({"ready": true, "startup_ms": started.elapsed().as_secs_f64() * 1000.0}));
    std::io::stdout().flush()?;
    for line in std::io::stdin().lock().lines() {
        let body: serve::RouteBody = serve::street::read(serde_json::from_str(&line?)?).map_err(|p| anyhow::anyhow!(p.message))?;
        let answer = match app.route(&body) {
            Ok(answer) => answer,
            Err(problem) => json!({"error": problem.message, "code": problem.code}),
        };
        println!("{answer}");
        std::io::stdout().flush()?;
    }

    Ok(())
}
