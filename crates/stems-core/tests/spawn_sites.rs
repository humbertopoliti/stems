//! Every child process is started through `stems_core::spawn` (or
//! `stems_runtime::spawn`), so no two forks of a process overlap: a source
//! file that builds a `Command` must not call `spawn`, `output` or `status`
//! on it itself.

use std::path::{Path, PathBuf};

fn sources(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap().flatten() {
        let path = entry.path();
        if path.is_dir() {
            sources(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

/// The two helpers, and test code.
fn exempt(file: &str) -> bool {
    file.ends_with("stems-core/src/spawn.rs")
        || file.ends_with("stems-runtime/src/spawn.rs")
        || file.ends_with("tests.rs")
        || file.contains("/tests/")
}

#[test]
fn commands_are_spawned_through_the_fork_lock() {
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let mut files = Vec::new();
    for krate in std::fs::read_dir(&crates).unwrap().flatten() {
        let src = krate.path().join("src");
        if src.is_dir() {
            sources(&src, &mut files);
        }
    }
    assert!(files.len() > 50, "found only {} sources", files.len());
    let mut bypassing = Vec::new();
    for file in files {
        let shown = file.display().to_string();
        if exempt(&shown) {
            continue;
        }
        let text = std::fs::read_to_string(&file).unwrap();
        let code = text.split("#[cfg(test)]").next().unwrap_or_default();
        if !code.contains("Command::new(") {
            continue;
        }
        let lines: Vec<&str> = code.lines().collect();
        for (i, line) in lines.iter().enumerate() {
            let direct = [".spawn()", ".output()", ".status()"]
                .iter()
                .any(|call| line.contains(call));
            // Holding the lock by hand is the one other way.
            let locked = lines[i.saturating_sub(2)..i]
                .iter()
                .any(|l| l.contains("fork_lock()"));
            if direct && !locked {
                bypassing.push(format!("{shown}:{}: {}", i + 1, line.trim()));
            }
        }
    }
    assert!(
        bypassing.is_empty(),
        "spawn these through `stems_core::spawn` / `stems_runtime::spawn`:\n{}",
        bypassing.join("\n")
    );
}
