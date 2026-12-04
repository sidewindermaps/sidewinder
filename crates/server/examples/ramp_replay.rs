//! Offline route/annotate replay for byte comparisons, excluding meta.ms.
//! Input JSONL: {"endpoint":"annotate", "body":{...}} (or "route").
//! Run with the graph path as the first argument; no sockets or side files.
use serde_json::{Value, json};
use sidewinder_core::{graph, hierarchy};
use sidewinder_server::{App, Map};
use std::io::{BufRead, Write};
fn main() {
    let path = std::path::PathBuf::from(std::env::args().nth(1).unwrap());
    let g = Box::leak(Box::new(graph::load(&path).unwrap()));
    let mut map = Map::new(g).with_region(path.file_stem().unwrap().to_str().unwrap());
    let hier = hierarchy::path_for(&path);
    if hier.exists() {
        if let Ok(pool) = hierarchy::Pool::load(&hier, g) {
            map = map.with_hierarchy(Some(std::sync::Arc::new(pool)));
        }
    }
    let app = App::of(map);
    app.warm();
    for line in std::io::stdin().lock().lines() {
        let value: Value = serde_json::from_str(&line.unwrap()).unwrap();
        let result = if value["endpoint"] == "annotate" {
            app.annotate(&sidewinder_server::street::read(value["body"].clone()).unwrap())
        } else {
            app.route(&sidewinder_server::street::read(value["body"].clone()).unwrap())
        };
        let mut answer = result.unwrap_or_else(|e| json!({"error":e.message,"code":e.code}));
        if let Some(e) = answer.get_mut("meta") {
            e.as_object_mut().unwrap().remove("ms");
        }
        println!("{answer}");
        std::io::stdout().flush().unwrap();
    }
}
