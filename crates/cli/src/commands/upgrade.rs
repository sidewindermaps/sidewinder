//! `sidewinder upgrade`: convert an existing v4 `.swmap` graph to the v5
//! hot/cold layout (`SWMAP005`), optionally carrying over its `.areas` and
//! `.char` sidecars.
use anyhow::{Result, ensure};
use sidewinder_core::graph;
use std::path::{Path, PathBuf};
use std::time::Instant;

#[derive(clap::Args)]
pub struct Args {
    /// Input `.swmap` file (format v4 or v5).
    #[arg(long)]
    graph: PathBuf,
    /// Output `SWMAP005` file path (must differ from `--graph`).
    #[arg(long)]
    out: PathBuf,
    /// Do not copy and re-stamp a sibling `.areas` sidecar if present.
    #[arg(long)]
    no_areas: bool,
    /// Do not copy and re-stamp a sibling `.char` sidecar if present.
    #[arg(long)]
    no_character: bool,
}

fn same_file(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    let (Ok(ma), Ok(mb)) = (std::fs::metadata(a), std::fs::metadata(b)) else {
        return false;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        ma.dev() == mb.dev() && ma.ino() == mb.ino()
    }
    #[cfg(not(unix))]
    {
        let _ = (ma, mb);
        match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
            (Ok(ca), Ok(cb)) => ca == cb,
            _ => false,
        }
    }
}

pub fn run(args: Args) -> Result<()> {
    let Args {
        graph,
        out,
        no_areas,
        no_character,
    } = args;
    ensure!(!same_file(&graph, &out), "--out must differ from --graph");
    if let Some(parent) = out.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    let t0 = Instant::now();
    let in_bytes = std::fs::metadata(&graph)?.len();
    let up = graph::upgrade_v5(&graph, &out)?;
    eprintln!(
        "upgraded {} ({:.1} MB) -> {} ({:.1} MB, SWMAP005) in {:.2?}",
        graph.display(),
        in_bytes as f64 / 1e6,
        out.display(),
        up.bytes as f64 / 1e6,
        t0.elapsed(),
    );
    eprintln!(
        "graph_id: {} -> {}",
        sidewinder_core::sha256::hex(&up.old_graph_id),
        sidewinder_core::sha256::hex(&up.new_graph_id),
    );
    if !no_areas {
        let src_areas = graph::areas_path(&graph);
        if src_areas.exists() {
            let dst_areas = graph::areas_path(&out);
            let t_areas = Instant::now();
            let area_bytes = graph::restamp_areas(&src_areas, &up.old_graph_id, &dst_areas, up.new_graph_id, up.n_edges, up.n_strings)?;
            eprintln!(
                "restamped {} -> {} ({:.1} MB) in {:.2?}",
                src_areas.display(),
                dst_areas.display(),
                area_bytes as f64 / 1e6,
                t_areas.elapsed(),
            );
        }
    }
    if !no_character {
        let src_char = graph::char_path(&graph);
        if src_char.exists() {
            let dst_char = graph::char_path(&out);
            let t_char = Instant::now();
            let char_bytes = graph::restamp_character(&src_char, &up.old_graph_id, &dst_char, up.new_graph_id, up.n_edges)?;
            eprintln!(
                "restamped {} -> {} ({:.1} MB) in {:.2?}",
                src_char.display(),
                dst_char.display(),
                char_bytes as f64 / 1e6,
                t_char.elapsed(),
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn same_file_detects_aliases_symlinks_and_hardlinks() {
        let dir = std::env::temp_dir().join(format!("sidewinder-upgrade-same-file-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let a = dir.join("map.swmap");
        let b = dir.join("other.swmap");
        std::fs::write(&a, b"v4").unwrap();

        assert!(same_file(&a, &a));
        assert!(same_file(&a, &dir.join(".").join("map.swmap")));
        assert!(!same_file(&a, &b));

        #[cfg(unix)]
        {
            let sym = dir.join("sym.swmap");
            std::os::unix::fs::symlink(&a, &sym).unwrap();
            assert!(same_file(&a, &sym));
            assert!(same_file(&sym, &a));

            let hard = dir.join("hard.swmap");
            std::fs::hard_link(&a, &hard).unwrap();
            assert!(same_file(&a, &hard));
        }

        std::fs::remove_dir_all(&dir).unwrap();
    }
}
