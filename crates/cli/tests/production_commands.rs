//! The engine's commands stay in `sidewinder`, with the flags production
//! passes (#113, item I). The servers run the cloud's binary, which has
//! these and the cloud's (downstream command tests
//! lists them all); everything else is `sidewinder-tools`'. A command added,
//! moved or removed changes this list on purpose.
use std::process::Command;

/// Each command (with its aliases' first name, as deploy/ calls it) and the
/// flags deploy/, the guards or docs/SERVER.md pass it.
const PRODUCTION: &[(&[&str], &[&str])] = &[
    (&["build"], &["--pbf", "--dem", "--region", "--area", "--within", "--out", "--sidewalks"]),
    (&["info"], &["--graph"]),
    (&["areas"], &["--graph", "--pbf", "--places"]),
    (&["hierarchy"], &["--graph", "--customize", "--order-file", "--threads"]),
    (&["landmarks"], &["--graph", "--workers", "--tile-memory-mib", "--car", "--models", "--tiles"]),
    (&["cells"], &["--graph"]),
    (&["holes"], &["--graph", "--out", "--min-km"]),
    (&["bench"], &["--graph", "--alt", "--hierarchy", "--model", "--trips", "--out", "--repeat"]),
    (
        &["route-trips"],
        &["--graph", "--landmarks", "--model", "--params", "--trips", "--out", "--repeat"],
    ),
    (&["busy-streets"], &["--graph", "--bbox", "--out"]),
    (&["crossing-data"], &["--graph", "--bbox", "--out"]),
    (&["route"], &["--graph", "--model", "--from", "--to"]),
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
        ],
    ),
    (&["pin"], &["--graph", "--warm", "--once", "--no-lock"]),
    (&["transit", "build"], &["--feeds", "--feed-dir", "--region", "--graph", "--out", "--date"]),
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
];

/// The commands `sidewinder --help` lists: production's, and nothing else.
const LISTED: &[&str] = &[
    "clients",
    "usage",
    "build",
    "info",
    "route",
    "busy-streets",
    "serve",
    "transit",
    "areas",
    "elevation-cells",
    "elevation-holes",
    "pin",
    "hierarchy",
    "landmarks",
    "route-trips",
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
fn tools_answer_their_help() {
    let bin = env!("CARGO_BIN_EXE_sidewinder-tools");
    let mut got = listed(&help(bin, &[]));
    got.sort();
    assert_eq!(
        got,
        [
            "api-replay",
            "ban-diff",
            "lanes",
            "potentials",
            "price-line",
            "score-lines",
            "sidewalks",
            "tags"
        ]
    );
    for name in got {
        help(bin, &[&name]);
    }
}
