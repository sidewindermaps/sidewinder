//! Engine subcommands kept in `sidewinder` and their documented flags.
//! Adding, moving, or removing a subcommand updates this list intentionally.
use std::process::Command;

/// Each command (with its primary name and aliases) and the core flags it exposes.
const PRODUCTION: &[(&[&str], &[&str])] = &[
    (
        &["build"],
        &["--pbf", "--dem", "--region", "--area", "--within", "--default-speeds", "--format", "--out"],
    ),
    (
        &["fetch-dem"],
        &["--bbox", "--pbf", "--graph", "--cells", "--out", "--resolution", "--jobs", "--dry-run"],
    ),
    (&["extract-places"], &["--pbf", "--out", "--region", "--bbox", "--min-quality"]),
    (&["info"], &["--graph"]),
    (&["areas"], &["--graph", "--pbf", "--places"]),
    (&["character"], &["--graph", "--pbf", "--from", "--out"]),
    (&["hierarchy"], &["--graph", "--customize", "--order-file", "--threads"]),
    (&["cells"], &["--graph"]),
    (&["holes"], &["--graph", "--out", "--min-km"]),
    (&["bench"], &["--graph", "--hierarchy", "--model", "--trips", "--out", "--repeat"]),
    (
        &["route-trips"],
        &["--graph", "--hierarchy", "--model", "--params", "--trips", "--out", "--repeat"],
    ),
    (&["busy-streets"], &["--graph", "--bbox", "--out"]),
    (&["crossing-data"], &["--graph", "--bbox", "--out"]),
    (&["route"], &["--graph", "--model", "--from", "--to", "--gpx"]),
    (
        &["annotate"],
        &[
            "--graph",
            "--gpx",
            "--mode",
            "--profile",
            "--audit",
            "--max-hotspots",
            "--repair",
            "--max-fixes",
            "--max-extra-duration",
            "--gpx-out",
            "--json",
        ],
    ),
    (
        &["serve"],
        &[
            "--graph",
            "--lazy-weights",
            "--transit",
            "--share",
            "--no-hierarchy",
            "--customize",
            "--customize-keep-free-gb",
            "--clients",
            "--usage-dir",
            "--host",
            "--port",
            "--workers",
            "--place-list",
            "--explore",
        ],
    ),
    (&["demo"], &["--port", "--host", "--no-open", "--dir"]),
    (&["build-region"], &["--out", "--dem", "--dem-dir", "--profiles", "--format", "--no-places"]),
    (&["pin"], &["--graph", "--warm", "--once", "--no-lock"]),
    (
        &["transit", "build"],
        &["--gtfs", "--feeds", "--feed-dir", "--region", "--graph", "--out", "--date"],
    ),
    (&["transit", "link"], &["--timetable", "--graph", "--out"]),
    (&["transit", "plan"], &["--graph", "--bodies", "--body"]),
    (&["clients", "init"], &["--file"]),
    (&["clients", "import-env"], &["--file", "--client", "--plan", "--env"]),
    (&["clients", "add"], &["--file", "--client", "--name", "--plan"]),
    (&["clients", "add-key"], &["--file", "--client"]),
    (&["clients", "revoke"], &["--file", "--client", "--key"]),
    (&["clients", "restore"], &["--file", "--from"]),
    (
        &["clients", "set-plan"],
        &["--file", "--plan", "--requests-per-second", "--burst", "--daily-requests", "--concurrent"],
    ),
    (&["clients", "list"], &["--file"]),
    (&["clients", "check"], &["--file"]),
    (&["usage"], &["--dir", "--day"]),
    (&["upgrade"], &["--graph", "--out", "--no-areas", "--no-character"]),
];

/// The commands `sidewinder --help` lists.
const LISTED: &[&str] = &[
    "build",
    "fetch-dem",
    "extract-places",
    "areas",
    "character",
    "hierarchy",
    "route",
    "serve",
    "transit",
    "info",
    "elevation-cells",
    "elevation-holes",
    "pin",
    "busy-streets",
    "route-trips",
    "annotate",
    "clients",
    "usage",
    "upgrade",
    "demo",
    "build-region",
];

fn help(bin: &str, args: &[&str]) -> String {
    let out = Command::new(bin).args(args).arg("--help").output().unwrap();
    assert!(out.status.success(), "{bin} {args:?} --help: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8(out.stdout).unwrap()
}

/// The names under "Commands:" in a help page.
fn listed(text: &str) -> Vec<String> {
    let block = text.split("Commands:").nth(1).unwrap_or("");
    block
        .lines()
        .skip(1)
        .take_while(|l| !l.trim().is_empty())
        .filter_map(|l| l.strip_prefix("  ")?.split_whitespace().next().map(str::to_string))
        .filter(|n| n != "help")
        .collect()
}

#[test]
fn production_commands_keep_their_flags() {
    let bin = env!("CARGO_BIN_EXE_sidewinder");
    for (path, flags) in PRODUCTION {
        let text = help(bin, path);
        let words: Vec<&str> = text.split(|c: char| c.is_whitespace() || c == ',').collect();
        for flag in *flags {
            assert!(words.contains(flag), "sidewinder {} has no {flag}", path.join(" "));
        }
    }
}

#[test]
fn sidewinder_lists_only_production_commands() {
    let mut got = listed(&help(env!("CARGO_BIN_EXE_sidewinder"), &[]));
    let mut want: Vec<String> = LISTED.iter().map(|s| s.to_string()).collect();
    got.sort();
    want.sort();
    assert_eq!(got, want, "a command added to or moved out of `sidewinder`: update this list on purpose");
    let mut transit = listed(&help(env!("CARGO_BIN_EXE_sidewinder"), &["transit"]));
    transit.sort();
    assert_eq!(transit, ["build", "link", "plan"]);
}

#[test]
fn cli_version_and_missing_dem_fail_cleanly() {
    let bin = env!("CARGO_BIN_EXE_sidewinder");
    let ver = Command::new(bin).arg("--version").output().unwrap();
    assert!(ver.status.success(), "--version failed: {}", String::from_utf8_lossy(&ver.stderr));
    let stdout = String::from_utf8_lossy(&ver.stdout);
    assert_eq!(
        stdout.trim(),
        format!("sidewinder {}", env!("CARGO_PKG_VERSION")),
        "unexpected --version output: {stdout}"
    );

    let root_help = help(bin, &[]);
    assert!(
        root_help.contains("Source: https://github.com/sidewindermaps/sidewinder"),
        "root --help missing source URL:\n{root_help}"
    );
    assert!(
        root_help.contains("License: AGPL-3.0-only — Copyright (c) 2026 Sidewinder Maps LLC"),
        "root --help missing license line:\n{root_help}"
    );

    let missing_dem = Command::new(bin)
        .args([
            "build",
            "--pbf",
            "nonexistent.osm.pbf",
            "--dem",
            "/nonexistent-sidewinder-dem-dir",
            "--out",
            "/tmp/sidewinder-should-not-write.swmap",
        ])
        .output()
        .unwrap();
    assert!(!missing_dem.status.success());
    let stderr = String::from_utf8_lossy(&missing_dem.stderr);
    assert!(
        stderr.contains("--dem") && stderr.contains("nonexistent-sidewinder-dem-dir"),
        "expected upfront --dem validation error, got: {stderr}"
    );
}

#[cfg(feature = "tools")]
#[test]
fn tools_answer_their_help() {
    let bin = env!("CARGO_BIN_EXE_sidewinder-tools");
    let mut got = listed(&help(bin, &[]));
    got.sort();
    assert_eq!(got, ["api-replay", "ban-diff", "lanes", "potentials", "price-line", "score-lines", "tags"]);
    for name in got {
        help(bin, &[&name]);
    }
}
