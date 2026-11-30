//! Loading behaviour on small temp workspaces and the broken examples.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use stems_config::{
    Codebase, ConfigErrors, ConfigPath, ConfigurationSource, DeferredKind, HealthPort, LoadOptions,
    PortRef, Resolved, ScriptSource, StemRuntime, Workspace, codes, load,
};

struct Ws {
    _dir: tempfile::TempDir,
    root: PathBuf,
}

impl Ws {
    fn new(files: &[(&str, &str)]) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap().join("integration");
        for (name, text) in files {
            let p = root.join(name);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, text).unwrap();
        }
        Self { _dir: dir, root }
    }

    fn opts(&self) -> LoadOptions {
        let mut env = HashMap::new();
        env.insert("HOME".to_string(), "/home/tester".to_string());
        env.insert("SECRET".to_string(), "s3cret".to_string());
        LoadOptions {
            workspace: Some(self.root.clone()),
            cwd: self.root.clone(),
            env,
            skip_local: false,
        }
    }

    fn load(&self) -> Resolved {
        load(self.opts()).unwrap_or_else(|e| panic!("load failed: {e}"))
    }

    fn fail(&self) -> ConfigErrors {
        load(self.opts()).expect_err("load should fail")
    }
}

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .unwrap()
}

fn env<'a>(ws: &'a Workspace, stem: &str, key: &str) -> &'a str {
    &ws.stem(stem).unwrap().env[key]
}

const BASIC: &str = r#"
schema_version: 1
name: demo
vars:
  user: app
stems:
  db:
    type: docker
    image: postgres:16
    ports: ["15432:5432"]
  api:
    type: process
    codebase: ../api
    ports: [{ name: http, port: 8080 }, { name: admin, port: 9090 }]
    depends_on: [db]
    scripts:
      setup: { command: npm ci, inputs: [package-lock.json] }
      start: npm run dev
  web:
    type: process
    codebase: ../web
    ports: [{ name: http, port: auto }]
"#;

// ---------------------------------------------------------------------------
// stems.local.yaml overlay
// ---------------------------------------------------------------------------

#[test]
fn local_overlay_disables_a_stem_but_keeps_it_listed() {
    let ws = Ws::new(&[
        ("stems.yaml", BASIC),
        ("stems.local.yaml", "stems:\n  web:\n    enabled: false\n"),
    ]);
    let r = ws.load();
    let w = &r.workspace;
    let enabled: Vec<_> = w.stems().map(|s| s.name.as_str()).collect();
    let disabled: Vec<_> = w.disabled_stems().map(|s| s.name.as_str()).collect();
    assert_eq!(enabled, ["db", "api"]);
    assert_eq!(disabled, ["web"]);
    assert!(!w.stem("web").unwrap().enabled);
    assert_eq!(w.stem("web").unwrap().ports[0].port, PortRef::Auto);
    assert_eq!(
        r.sources,
        [ws.root.join("stems.yaml"), ws.root.join("stems.local.yaml")]
    );
    assert_eq!(w.stems_in_order().len(), 2);
}

#[test]
fn local_overlay_overrides_codebase_env_and_scripts_per_key() {
    let ws = Ws::new(&[
        ("stems.yaml", BASIC),
        (
            "stems.local.yaml",
            "stems:\n  api:\n    codebase: ~/work/api\n    env: { EXTRA: '1' }\n    scripts:\n      setup: npm install\n",
        ),
    ]);
    let w = ws.load().workspace;
    let api = w.stem("api").unwrap();
    assert_eq!(
        api.codebase,
        Some(Codebase::Local {
            path: "/home/tester/work/api".into()
        })
    );
    assert_eq!(api.env["EXTRA"], "1");
    // setup replaced whole (inputs gone), start untouched.
    assert_eq!(
        api.scripts["setup"].source,
        ScriptSource::Command("npm install".into())
    );
    assert!(api.scripts["setup"].inputs.is_empty());
    assert_eq!(
        api.scripts["start"].source,
        ScriptSource::Command("npm run dev".into())
    );
    assert_eq!(
        api.scripts["setup"].cwd,
        PathBuf::from("/home/tester/work/api")
    );
}

#[test]
fn local_env_records_keys_set_by_the_local_file() {
    let ws = Ws::new(&[
        (
            "stems.yaml",
            "env: { SHARED: base, LOG: info }\nstems:\n  api:\n    type: process\n    env: { OWN: committed, KEEP: yes }\n  db:\n    type: process\n",
        ),
        (
            "stems.local.yaml",
            "env: { LOG: debug }\nstems:\n  api:\n    env: { OWN: mine, NEW: '${var.x}' }\nvars: { x: local-var }\n",
        ),
    ]);
    let w = ws.load().workspace;
    let api = w.stem("api").unwrap();
    let local: Vec<(&str, &str)> = api
        .local_env
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    assert_eq!(
        local,
        [("LOG", "debug"), ("NEW", "local-var"), ("OWN", "mine")]
    );
    assert_eq!(api.env["KEEP"], "yes");
    assert_eq!(api.env["SHARED"], "base");
    let db = w.stem("db").unwrap();
    assert_eq!(db.local_env.len(), 1);
    assert_eq!(db.local_env["LOG"], "debug");
}

#[test]
fn local_env_is_empty_without_a_local_file() {
    let w = Ws::new(&[("stems.yaml", BASIC)]).load().workspace;
    assert!(w.stems.values().all(|s| s.local_env.is_empty()));
}

#[test]
fn bare_string_scripts_naming_an_existing_file_are_files() {
    let ws = Ws::new(&[
        (
            "stems.yaml",
            "scripts:\n  bootstrap: scripts/boot.sh\nstems:\n  db:\n    type: process\n    scripts:\n      seed: scripts/db/seed.sh\n      reset: scripts/db/missing.sh\n      start: sh scripts/db/seed.sh\n",
        ),
        ("scripts/boot.sh", "#!/bin/sh\n"),
        ("scripts/db/seed.sh", "#!/bin/sh\n"),
    ]);
    let w = ws.load().workspace;
    assert_eq!(
        w.scripts["bootstrap"].source,
        ScriptSource::File(ws.root.join("scripts/boot.sh"))
    );
    let db = w.stem("db").unwrap();
    assert_eq!(
        db.scripts["seed"].source,
        ScriptSource::File(ws.root.join("scripts/db/seed.sh"))
    );
    assert_eq!(
        db.scripts["reset"].source,
        ScriptSource::Command("scripts/db/missing.sh".into())
    );
    assert_eq!(
        db.scripts["start"].source,
        ScriptSource::Command("sh scripts/db/seed.sh".into())
    );
}

#[test]
fn restart_defaults_to_on_failure_with_five_restarts() {
    let w = Ws::new(&[("stems.yaml", BASIC)]).load().workspace;
    let r = &w.stem("api").unwrap().restart;
    assert_eq!(r.policy, stems_config::RestartPolicy::OnFailure);
    assert_eq!(r.max, 5);
}

#[test]
fn skip_local_ignores_the_overlay() {
    let ws = Ws::new(&[
        ("stems.yaml", BASIC),
        ("stems.local.yaml", "stems:\n  web:\n    enabled: false\n"),
    ]);
    let mut o = ws.opts();
    o.skip_local = true;
    let r = load(o).unwrap();
    assert!(r.workspace.stem("web").unwrap().enabled);
    assert_eq!(r.sources.len(), 1);
}

// ---------------------------------------------------------------------------
// extends / include
// ---------------------------------------------------------------------------

#[test]
fn extends_and_include_merge_in_order() {
    let ws = Ws::new(&[
        (
            "base/org.yaml",
            "vars: { region: eu, user: base }\nlogs: { keep: 9 }\nstems:\n  cache: { type: docker, image: redis:7 }\n",
        ),
        (
            "stems.yaml",
            "extends: base/org.yaml\ninclude: [teams/payments.yaml]\nname: child\nvars: { user: child }\nstems:\n  api: { type: process, env: { WHO: '${var.user}-${var.region}' } }\n",
        ),
        (
            "teams/payments.yaml",
            "include: [../shared/extra.yaml]\nvars: { user: from-include }\nstems:\n  payments: { type: process, env: { R: '${var.region}' } }\n",
        ),
        (
            "shared/extra.yaml",
            "stems:\n  audit: { type: external, health: { url: 'http://x' } }\n",
        ),
    ]);
    let r = ws.load();
    let w = &r.workspace;
    assert_eq!(
        w.vars["user"], "child",
        "the including file wins over base and includes"
    );
    assert_eq!(w.vars["region"], "eu");
    assert_eq!(w.logs.keep, 9);
    let names: Vec<_> = w.stems.keys().map(String::as_str).collect();
    assert_eq!(names, ["cache", "audit", "payments", "api"]);
    assert_eq!(env(w, "api", "WHO"), "child-eu");
    assert_eq!(env(w, "payments", "R"), "eu");
    let rel: Vec<_> = r
        .sources
        .iter()
        .map(|p| p.strip_prefix(&ws.root).unwrap().display().to_string())
        .collect();
    assert_eq!(
        rel,
        [
            "base/org.yaml",
            "shared/extra.yaml",
            "teams/payments.yaml",
            "stems.yaml"
        ]
    );
    // Spans point at the file that supplied the effective value.
    let s = r.spans.get(&"stems.audit".parse().unwrap()).unwrap();
    assert_eq!(s.file, ws.root.join("shared/extra.yaml"));
}

#[test]
fn missing_include_is_an_error() {
    let ws = Ws::new(&[("stems.yaml", "include: [nope.yaml]\n")]);
    let e = ws.fail();
    assert_eq!(e.errors[0].code, codes::INCLUDE_NOT_FOUND);
    assert!(e.errors[0].message.contains("nope.yaml"));
}

#[test]
fn include_cycle_is_an_error() {
    let ws = Ws::new(&[
        ("stems.yaml", "include: [a.yaml]\n"),
        ("a.yaml", "include: [b.yaml]\n"),
        ("b.yaml", "include: [a.yaml]\n"),
    ]);
    let e = ws.fail();
    assert_eq!(e.errors[0].code, codes::INCLUDE_CYCLE);
}

#[test]
fn duplicate_stem_across_includes_is_an_error_with_both_files() {
    let ws = Ws::new(&[
        ("stems.yaml", "include: [teams/a.yaml, teams/b.yaml]\n"),
        ("teams/a.yaml", "stems:\n  pay: { type: process }\n"),
        ("teams/b.yaml", "stems:\n  pay: { type: process }\n"),
    ]);
    let e = ws.fail();
    assert_eq!(e.errors[0].code, codes::DUPLICATE_STEM);
    let d = e.errors[0].details.as_ref().unwrap();
    assert_eq!(d["stem"], "pay");
    let files: Vec<String> = d["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f.as_str().unwrap().to_string())
        .collect();
    assert_eq!(
        files,
        [
            ws.root.join("teams/a.yaml").display().to_string(),
            ws.root.join("teams/b.yaml").display().to_string()
        ]
    );
    assert_eq!(e.errors[0].path, Some("stems.pay".parse().unwrap()));

    // An included stem redefined by the including file is a duplicate too.
    let ws = Ws::new(&[
        (
            "stems.yaml",
            "include: [a.yaml]\nstems:\n  pay: { type: process }\n",
        ),
        ("a.yaml", "stems:\n  pay: { type: process }\n"),
    ]);
    assert_eq!(ws.fail().errors[0].code, codes::DUPLICATE_STEM);
}

#[test]
fn extends_bases_and_the_local_file_may_override_stems() {
    let ws = Ws::new(&[
        (
            "base.yaml",
            "stems:\n  pay: { type: process, env: { A: base } }\n",
        ),
        (
            "stems.yaml",
            "extends: base.yaml\ninclude: [a.yaml, a.yaml]\nstems:\n  pay: { env: { A: child } }\n",
        ),
        ("a.yaml", "stems:\n  other: { type: process }\n"),
        ("stems.local.yaml", "stems:\n  pay: { enabled: false }\n"),
    ]);
    let r = ws.load();
    let pay = r.workspace.stem("pay").unwrap();
    assert!(!pay.enabled);
    assert_eq!(pay.env["A"], "child");
}

#[test]
fn extends_chain_is_limited_to_five() {
    let mut files: Vec<(String, String)> = vec![("stems.yaml".into(), "extends: b1.yaml\n".into())];
    for i in 1..=5 {
        files.push((format!("b{i}.yaml"), format!("extends: b{}.yaml\n", i + 1)));
    }
    files.push(("b6.yaml".into(), "vars: { deep: '1' }\n".into()));
    let refs: Vec<(&str, &str)> = files
        .iter()
        .map(|(a, b)| (a.as_str(), b.as_str()))
        .collect();
    let e = Ws::new(&refs).fail();
    assert_eq!(e.errors[0].code, codes::INCLUDE_CYCLE);
    assert!(
        e.errors[0].message.contains("deeper than 5"),
        "{}",
        e.errors[0].message
    );
    assert!(e.errors[0].hint.as_deref().unwrap().contains("at most 5"));

    // Five hops are fine.
    let mut files: Vec<(String, String)> = vec![("stems.yaml".into(), "extends: b1.yaml\n".into())];
    for i in 1..=4 {
        files.push((format!("b{i}.yaml"), format!("extends: b{}.yaml\n", i + 1)));
    }
    files.push(("b5.yaml".into(), "vars: { deep: '1' }\n".into()));
    let refs: Vec<(&str, &str)> = files
        .iter()
        .map(|(a, b)| (a.as_str(), b.as_str()))
        .collect();
    assert_eq!(Ws::new(&refs).load().workspace.vars["deep"], "1");
}

#[test]
fn nested_extends_resolve_relative_to_their_own_file() {
    let ws = Ws::new(&[
        ("stems.yaml", "extends: org/base.yaml\n"),
        (
            "org/base.yaml",
            "extends: ../shared/root.yaml\ninclude: [parts/p.yaml]\n",
        ),
        ("org/parts/p.yaml", "vars: { part: p }\n"),
        ("shared/root.yaml", "vars: { root: r }\n"),
    ]);
    let r = ws.load();
    assert_eq!(r.workspace.vars["part"], "p");
    assert_eq!(r.workspace.vars["root"], "r");
}

// ---------------------------------------------------------------------------
// Substitution
// ---------------------------------------------------------------------------

#[test]
fn every_substitution_form() {
    let yaml = r#"
name: subst
vars:
  a: "${var.b}-a"
  b: "${var.c}-b"
  c: c
  web_url: "http://${stem.web.host}:${stem.web.port}"
stems:
  db:
    type: docker
    image: postgres:16
    ports: ["15432:5432"]
  web:
    type: process
    codebase: ../web
    ports: [{ name: http, port: auto }]
    health: { type: tcp }
    outputs: { URL: "http://localhost:${stem.self.port}" }
  api:
    type: process
    codebase: ../api
    ports: [{ name: http, port: 8080 }, { name: admin, port: 9090 }]
    env:
      CHAIN: "${var.a}"
      ENV: "${env.SECRET}"
      ROOT: "${workspace.root}"
      WSNAME: "${workspace.name}"
      CODE: "${codebase}/src"
      DB: "${stem.db.port}"
      ADMIN: "${stem.api.ports.admin}"
      HOST: "${stem.db.host}"
      SELF: "${stem.self.port}"
      WEB: "${var.web_url}"
      TOKEN: "${stem.db.outputs.TOKEN}"
      SHELL_VAR: "${HOME} and $PATH"
      ESCAPED: "$${var.a}"
    health: { type: http, url: "http://localhost:${stem.self.ports.http}/healthz" }
"#;
    let ws = Ws::new(&[("stems.yaml", yaml)]);
    let r = ws.load();
    assert!(r.diagnostics.is_empty(), "{:#?}", r.diagnostics);
    let w = &r.workspace;
    let e = |k| env(w, "api", k);
    assert_eq!(e("CHAIN"), "c-b-a");
    assert_eq!(e("ENV"), "s3cret");
    assert_eq!(e("ROOT"), ws.root.display().to_string());
    assert_eq!(e("WSNAME"), "subst");
    assert_eq!(
        e("CODE"),
        format!("{}/src", ws.root.parent().unwrap().join("api").display())
    );
    assert_eq!(e("DB"), "15432");
    assert_eq!(e("ADMIN"), "9090");
    assert_eq!(e("HOST"), "localhost");
    assert_eq!(e("SELF"), "8080");
    assert_eq!(e("WEB"), "http://localhost:${stem.web.port}");
    assert_eq!(e("TOKEN"), "${stem.db.outputs.TOKEN}");
    assert_eq!(e("SHELL_VAR"), "${HOME} and $PATH");
    assert_eq!(e("ESCAPED"), "${var.a}");
    assert_eq!(
        w.stem("api")
            .unwrap()
            .health
            .as_ref()
            .unwrap()
            .url
            .as_deref(),
        Some("http://localhost:8080/healthz")
    );
    // Auto ports: `self` is rewritten to the stem name and recorded.
    let web = w.stem("web").unwrap();
    assert_eq!(
        web.outputs["URL"],
        stems_config::Output::Value("http://localhost:${stem.web.port}".into())
    );
    assert_eq!(
        web.health.as_ref().unwrap().port,
        Some(HealthPort::Deferred("${stem.web.port}".into()))
    );
    let deferred: Vec<(String, String, DeferredKind)> = r
        .deferred
        .iter()
        .map(|d| (d.path.to_string(), d.reference.clone(), d.kind))
        .collect();
    for want in [
        ("vars.web_url", "stem.web.port", DeferredKind::AutoPort),
        ("stems.api.env.WEB", "stem.web.port", DeferredKind::AutoPort),
        (
            "stems.api.env.TOKEN",
            "stem.db.outputs.TOKEN",
            DeferredKind::Output,
        ),
        (
            "stems.web.outputs.URL",
            "stem.web.port",
            DeferredKind::AutoPort,
        ),
        (
            "stems.web.health.port",
            "stem.web.port",
            DeferredKind::AutoPort,
        ),
    ] {
        let want = (want.0.to_string(), want.1.to_string(), want.2);
        assert!(
            deferred.contains(&want),
            "missing {want:?} in {deferred:#?}"
        );
    }
}

#[test]
fn variable_cycle_is_reported_once_and_does_not_hang() {
    let yaml = r#"
vars:
  a: "x${var.b}"
  b: "y${var.a}"
  ok: fine
stems:
  api: { type: process, env: { A: "${var.a}", OK: "${var.ok}" } }
"#;
    let ws = Ws::new(&[("stems.yaml", yaml)]);
    let r = ws.load();
    let cycles: Vec<_> = r
        .diagnostics
        .iter()
        .filter(|d| d.message.contains("cycle"))
        .collect();
    assert_eq!(cycles.len(), 1, "{:#?}", r.diagnostics);
    assert_eq!(cycles[0].code, codes::UNRESOLVED_VARIABLE);
    assert!(
        cycles[0].message.contains("a -> b -> a"),
        "{}",
        cycles[0].message
    );
    assert_eq!(cycles[0].path.as_ref().unwrap().to_string(), "vars.a");
    assert!(cycles[0].location.is_some());
    assert_eq!(env(&r.workspace, "api", "A"), "${var.a}");
    assert_eq!(env(&r.workspace, "api", "OK"), "fine");
}

#[test]
fn unresolvable_references_become_located_diagnostics() {
    let yaml = r#"
stems:
  db: { type: docker, image: x }
  api:
    type: process
    env:
      A: "${var.nope}"
      B: "${env.NOT_SET}"
      C: "${stem.ghost.port}"
      D: "${stem.db.port}"
      E: "${stem.db.flavour}"
      F: "${codebase}"
      G: "${workspace.colour}"
scripts:
  x: "echo ${stem.self.port}"
"#;
    let ws = Ws::new(&[("stems.yaml", yaml)]);
    let r = ws.load();
    let got: Vec<(String, &str)> = r
        .diagnostics
        .iter()
        .map(|d| (d.path.as_ref().unwrap().to_string(), d.code.as_str()))
        .collect();
    for k in ["A", "B", "C", "D", "E", "F", "G"] {
        assert!(
            got.contains(&(format!("stems.api.env.{k}"), codes::UNRESOLVED_VARIABLE)),
            "{k}: {got:#?}"
        );
    }
    assert!(got.contains(&("scripts.x".into(), codes::UNRESOLVED_VARIABLE)));
    let a = r
        .diagnostics
        .iter()
        .find(|d| d.message.contains("var.nope"))
        .unwrap();
    let loc = a.location.as_ref().unwrap();
    assert_eq!(
        (loc.file.clone(), loc.line),
        (ws.root.join("stems.yaml"), 7)
    );
    assert!(a.hint.is_some());
}

// ---------------------------------------------------------------------------
// Schema errors and defaults
// ---------------------------------------------------------------------------

#[test]
fn bad_schema_example_fails_with_path_and_location() {
    let dir = repo_root().join("examples/workspaces/broken/bad-schema");
    let e = load(LoadOptions {
        workspace: Some(dir.clone()),
        cwd: dir.clone(),
        ..Default::default()
    })
    .unwrap_err();
    let d = &e.errors[0];
    assert_eq!(d.code, codes::SCHEMA_INVALID);
    assert_eq!(d.path.as_ref().unwrap().to_string(), "stems.shop-api.type");
    assert!(d.message.contains("rocket"), "{}", d.message);
    let loc = d.location.as_ref().unwrap();
    assert_eq!(loc.line, 8);
    assert!(loc.file.ends_with("bad-schema/stems.yaml"));
}

#[test]
fn unresolved_variable_example_matches_expected() {
    let dir = repo_root().join("examples/workspaces/broken/unresolved-variable");
    let r = load(LoadOptions {
        workspace: Some(dir.clone()),
        cwd: dir,
        ..Default::default()
    })
    .unwrap();
    let d = &r.diagnostics[0];
    assert_eq!(d.code, codes::UNRESOLVED_VARIABLE);
    assert_eq!(
        d.path.as_ref().unwrap().to_string(),
        "stems.shop-api.env.DATABASE_URL"
    );
    assert!(d.message.contains("var.nope"));
}

#[test]
fn every_broken_example_parses_except_bad_schema() {
    for entry in fs::read_dir(repo_root().join("examples/workspaces/broken")).unwrap() {
        let dir = entry.unwrap().path();
        let res = load(LoadOptions {
            workspace: Some(dir.clone()),
            cwd: dir.clone(),
            ..Default::default()
        });
        let bad = dir.ends_with("bad-schema");
        assert_eq!(res.is_err(), bad, "{}: {:?}", dir.display(), res.err());
    }
}

#[test]
fn unknown_fields_are_rejected_with_a_path() {
    let ws = Ws::new(&[(
        "stems.yaml",
        "stems:\n  api:\n    type: process\n    colour: blue\n",
    )]);
    let d = &ws.fail().errors[0];
    assert_eq!(d.code, codes::SCHEMA_INVALID);
    assert_eq!(d.path.as_ref().unwrap().to_string(), "stems.api.colour");
    assert!(d.message.contains("colour"), "{}", d.message);
    assert_eq!(d.location.as_ref().unwrap().line, 4);

    let ws = Ws::new(&[(
        "stems.yaml",
        "stems:\n  api:\n    type: process\n    scripts:\n      seed: { file: a.sh, colour: x }\n",
    )]);
    let d = &ws.fail().errors[0];
    assert_eq!(
        d.path.as_ref().unwrap().to_string(),
        "stems.api.scripts.seed"
    );
    assert!(d.message.contains("colour"), "{}", d.message);
}

#[test]
fn yaml_syntax_errors_are_located() {
    let ws = Ws::new(&[("stems.yaml", "stems:\n  api: [unclosed\n")]);
    let d = &ws.fail().errors[0];
    assert_eq!(d.code, codes::SCHEMA_INVALID);
    assert!(d.location.is_some());
}

#[test]
fn missing_type_after_merge_is_an_error() {
    let ws = Ws::new(&[("stems.yaml", "stems:\n  api:\n    description: no type\n")]);
    let d = &ws.fail().errors[0];
    assert_eq!(d.path.as_ref().unwrap().to_string(), "stems.api.type");
    assert_eq!(d.location.as_ref().unwrap().line, 2);
}

#[test]
fn fields_of_another_stem_type_are_diagnosed() {
    let ws = Ws::new(&[(
        "stems.yaml",
        "stems:\n  api:\n    type: process\n    image: node:20\n    service: x\n",
    )]);
    let r = ws.load();
    let paths: Vec<String> = r
        .diagnostics
        .iter()
        .map(|d| d.path.as_ref().unwrap().to_string())
        .collect();
    assert_eq!(paths, ["stems.api.image", "stems.api.service"]);
    assert!(
        r.diagnostics
            .iter()
            .all(|d| d.code == codes::SCHEMA_INVALID)
    );
}

#[test]
fn defaults_fill_an_empty_stem() {
    let ws = Ws::new(&[(
        "stems.yaml",
        "stems:\n  p: { type: process, ports: [3000] }\n  d: { type: docker, image: x, ports: [80] }\n  c: { type: compose, file: dc.yml }\n  e: { type: external }\n",
    )]);
    let w = ws.load().workspace;
    assert_eq!(w.name, "integration");
    let p = w.stem("p").unwrap();
    assert_eq!(p.ports[0].name, "port0");
    assert_eq!(p.ports[0].container_port, None);
    assert_eq!(
        p.health.as_ref().unwrap().kind,
        stems_config::HealthType::Process
    );
    match &p.runtime {
        StemRuntime::Process(s) => {
            assert_eq!(s.cwd, ws.root);
            assert_eq!(s.shell, "/bin/sh");
        }
        other => panic!("{other:?}"),
    }
    let d = w.stem("d").unwrap();
    assert_eq!(d.ports[0].container_port, Some(80));
    assert_eq!(
        d.health.as_ref().unwrap().kind,
        stems_config::HealthType::Docker
    );
    match &w.stem("c").unwrap().runtime {
        StemRuntime::Compose(c) => {
            assert_eq!(c.service, "c");
            assert_eq!(c.project_name, "stems-integration");
            assert_eq!(c.file.as_deref(), Some(ws.root.join("dc.yml").as_path()));
        }
        other => panic!("{other:?}"),
    }
    assert!(w.stem("e").unwrap().health.is_none());
}

#[test]
fn git_codebases_get_a_managed_directory() {
    let ws = Ws::new(&[(
        "stems.yaml",
        "repos_dir: checkouts\nstems:\n  a: { type: process, codebase: 'git@github.com:acme/a.git' }\n  b: { type: process, codebase: { git: 'https://x/b.git', ref: main } }\n",
    )]);
    let w = ws.load().workspace;
    assert_eq!(
        w.stem("a").unwrap().codebase,
        Some(Codebase::Git {
            url: "git@github.com:acme/a.git".into(),
            git_ref: None,
            path: ws.root.join("checkouts/a"),
        })
    );
    assert_eq!(
        w.stem("b").unwrap().codebase,
        Some(Codebase::Git {
            url: "https://x/b.git".into(),
            git_ref: Some("main".into()),
            path: ws.root.join("checkouts/b"),
        })
    );
}

#[test]
fn span_index_covers_nested_paths() {
    let r = load(LoadOptions {
        workspace: Some(repo_root().join("examples/workspaces/hello-shop")),
        cwd: repo_root(),
        skip_local: true,
        ..Default::default()
    })
    .unwrap();
    let p: ConfigPath = "stems.shop-api.depends_on[1].stem".parse().unwrap();
    let s = r.spans.get(&p).expect("span for depends_on[1].stem");
    let text = fs::read_to_string(&s.file).unwrap();
    let line = text.lines().nth(s.line - 1).unwrap();
    assert!(line.contains("stem: redis"), "{line}");
}

#[test]
fn resolved_model_roundtrips_through_json() {
    let r = load(LoadOptions {
        workspace: Some(repo_root().join("examples/workspaces/hello-shop")),
        cwd: repo_root(),
        skip_local: true,
        ..Default::default()
    })
    .unwrap();
    let json = serde_json::to_string(&r.workspace).unwrap();
    let back: Workspace = serde_json::from_str(&json).unwrap();
    assert_eq!(back, r.workspace);
    let v: serde_json::Value = serde_json::from_str(&json).unwrap();
    assert_eq!(v["stems"]["shop-web"]["type"], "process");
    assert_eq!(v["stems"]["shop-web"]["enabled"], true);
}

#[test]
fn include_demo_fixture_resolves() {
    let dir = repo_root().join("tests/fixtures/workspaces/include-demo");
    let r = load(LoadOptions {
        workspace: Some(dir.clone()),
        cwd: dir,
        skip_local: true,
        ..Default::default()
    })
    .unwrap();
    assert!(r.diagnostics.is_empty(), "{:#?}", r.diagnostics);
    let w = &r.workspace;
    assert_eq!(w.vars["region"], "eu");
    assert_eq!(w.vars["owner"], "child");
    assert_eq!(w.logs.keep, 3);
    assert_eq!(env(w, "payments", "GATEWAY_URL"), "http://localhost:18190");
    assert_eq!(env(w, "gateway", "OWNER"), "child");
    assert_eq!(r.sources.len(), 3);
}

#[test]
fn local_example_profile_alias_parses() {
    // hello-shop's stems.local.yaml.example uses `profiles: { default: backend }`.
    let ws = Ws::new(&[
        (
            "stems.yaml",
            "profiles: { default: [a], backend: [b] }\nstems: {}\n",
        ),
        ("stems.local.yaml", "profiles:\n  default: backend\n"),
    ]);
    let w = ws.load().workspace;
    assert_eq!(
        w.profiles["default"],
        stems_config::Profile::Alias("backend".into())
    );
    assert_eq!(
        w.profiles["backend"],
        stems_config::Profile::Stems(vec!["b".into()])
    );
}

#[test]
fn outputs_forms_and_invalid_names() {
    let ws = Ws::new(&[(
        "stems.yaml",
        "stems:\n  api:\n    type: process\n    ports: [8080]\n    outputs:\n      URL: \"http://localhost:${stem.self.port}\"\n      N: 3\n      TOKEN: { command: \"cat $STEMS_STATE_DIR/token\", secret: true }\n      PLAIN: { command: \"echo x\" }\n      bad-name: x\n      9LIVES: y\n",
    )]);
    let r = ws.load();
    let api = r.workspace.stem("api").unwrap();
    use stems_config::Output;
    assert_eq!(
        api.outputs["URL"],
        Output::Value("http://localhost:8080".into())
    );
    assert_eq!(api.outputs["N"], Output::Value("3".into()));
    assert_eq!(
        api.outputs["TOKEN"],
        Output::Command {
            command: "cat $STEMS_STATE_DIR/token".into(),
            secret: true
        }
    );
    assert!(api.outputs["TOKEN"].is_secret());
    assert!(!api.outputs["PLAIN"].is_secret());
    assert_eq!(api.outputs.len(), 4, "invalid names are dropped");
    let paths: Vec<String> = r
        .diagnostics
        .iter()
        .map(|d| d.path.as_ref().unwrap().to_string())
        .collect();
    assert_eq!(
        paths,
        ["stems.api.outputs.bad-name", "stems.api.outputs.9LIVES"]
    );
    assert!(
        r.diagnostics
            .iter()
            .all(|d| d.code == codes::SCHEMA_INVALID)
    );
    // `show` serialises the declaration as written (no value exists at config time).
    let v = serde_json::to_value(api).unwrap();
    assert_eq!(
        v["outputs"]["TOKEN"],
        serde_json::json!({ "command": "cat $STEMS_STATE_DIR/token", "secret": true })
    );

    let ws = Ws::new(&[(
        "stems.yaml",
        "stems:\n  api:\n    type: process\n    outputs:\n      T: { command: x, secret: true, extra: 1 }\n",
    )]);
    assert_eq!(ws.fail().errors[0].code, codes::SCHEMA_INVALID);
}

// ---------------------------------------------------------------------------
// A local `ports` override drives the primary port (and references to it),
// with or without a variant; `container_port` is kept by port name.
// ---------------------------------------------------------------------------

const PORTS: &str = r#"
schema_version: 1
name: ports
stems:
  a:
    type: process
    command: python3 app.py
    ports: [{ name: http, port: 18301 }]
    health: { type: http, url: "http://127.0.0.1:${stem.a.port}/healthz" }
    variants:
      docker:
        type: docker
        image: shop-api
        ports: [{ name: http, port: 18301, container_port: 8080 }]
  b:
    type: process
    command: python3 app.py
    depends_on: [a]
    env: { API_URL: "http://127.0.0.1:${stem.a.port}", API_HTTP: "${stem.a.ports.http}" }
    ports: [{ name: http, port: 18302 }]
"#;

#[test]
fn local_ports_override_is_the_resolved_primary_port() {
    for variant in ["", "    variant: docker\n"] {
        let local = format!(
            "stems:\n  a:\n{variant}    ports: [{{ name: http, port: 20020 }}]\n  b:\n    ports: [{{ name: http, port: 20021 }}]\n"
        );
        let ws = Ws::new(&[("stems.yaml", PORTS), ("stems.local.yaml", &local)]);
        let r = ws.load();
        assert!(r.diagnostics.is_empty(), "{:?}", r.diagnostics);
        let w = &r.workspace;
        let a = w.stem("a").unwrap();
        let p = a.primary_port().unwrap();
        assert_eq!(p.name, "http");
        assert_eq!(p.port, PortRef::Fixed(20020), "variant {variant:?}");
        let container = if variant.is_empty() { None } else { Some(8080) };
        assert_eq!(p.container_port, container, "variant {variant:?}");
        assert_eq!(a.ports.len(), 1);
        assert_eq!(
            w.stem("b").unwrap().primary_port().unwrap().port,
            PortRef::Fixed(20021)
        );
        assert_eq!(env(w, "b", "API_URL"), "http://127.0.0.1:20020");
        assert_eq!(env(w, "b", "API_HTTP"), "20020");
        let health = serde_json::to_value(&a.health).unwrap();
        assert!(
            health
                .to_string()
                .contains("http://127.0.0.1:20020/healthz"),
            "{health}"
        );
    }
}

#[test]
fn docker_pull_policy_defaults_to_missing_and_is_image_only() {
    let ws = Ws::new(&[(
        "stems.yaml",
        "stems:\n  a: { type: docker, image: 'ghcr.io/acme/a:latest', pull: always }\n  b: { type: docker, image: x }\n",
    )]);
    let r = ws.load();
    assert!(r.diagnostics.is_empty(), "{:?}", r.diagnostics);
    let pull = |n: &str| match &r.workspace.stem(n).unwrap().runtime {
        StemRuntime::Docker(d) => d.pull,
        other => panic!("{other:?}"),
    };
    assert_eq!(pull("a"), stems_config::PullPolicy::Always);
    assert_eq!(pull("b"), stems_config::PullPolicy::Missing);

    let e = Ws::new(&[(
        "stems.yaml",
        "stems:\n  c: { type: docker, image: x, pull: sometimes }\n",
    )])
    .fail();
    assert!(e.to_string().contains("stems.c.pull"), "{e}");

    let ws = Ws::new(&[(
        "stems.yaml",
        "stems:\n  p: { type: process, command: run, pull: always }\n  b: { type: docker, build: {}, pull: never }\n",
    )]);
    let paths: Vec<String> = ws
        .load()
        .diagnostics
        .iter()
        .map(|d| format!("{} {}", d.code, d.path.as_ref().unwrap()))
        .collect();
    assert_eq!(
        paths,
        ["SCHEMA_INVALID stems.p.pull", "SCHEMA_INVALID stems.b.pull"]
    );
}

#[test]
fn a_variant_can_pull_an_image_instead_of_running_locally() {
    let ws = Ws::new(&[(
        "stems.yaml",
        "stems:\n  api:\n    type: process\n    command: python3 app.py\n    ports: [{ name: http, port: 18080 }]\n    variant: published\n    variants:\n      published:\n        type: docker\n        image: europe-west2-docker.pkg.dev/proj/repo/api:main\n        pull: always\n        ports: [{ name: http, port: 18080, container_port: 8080 }]\n",
    )]);
    let r = ws.load();
    assert!(r.diagnostics.is_empty(), "{:?}", r.diagnostics);
    let api = r.workspace.stem("api").unwrap();
    match &api.runtime {
        StemRuntime::Docker(d) => {
            assert_eq!(
                d.image.as_deref(),
                Some("europe-west2-docker.pkg.dev/proj/repo/api:main")
            );
            assert_eq!(d.pull, stems_config::PullPolicy::Always);
            assert!(d.build.is_none());
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(api.ports[0].container_port, Some(8080));
}

// ---------------------------------------------------------------------------
// Configurations
// ---------------------------------------------------------------------------

const WITH_CONFIGURATIONS: &str = r#"
name: demo
default_configuration: ci
configurations:
  ci:
    env: { CI: "1" }
    stems:
      api: { variant: slow, env: { FROM: configuration } }
      web: { enabled: false }
  docker: configurations/docker.yaml
stems:
  api:
    type: process
    command: python3 app.py
    env: { FROM: base }
    variants:
      slow: { env: { SLOW: "1" } }
      docker: { type: docker, image: api }
  web:
    type: process
    command: python3 serve.py
"#;

const DOCKER_CONFIGURATION: &str = "stems:\n  api: { variant: docker, env: { FROM: file } }\n";

fn configuration_names(ws: &Workspace) -> Vec<&str> {
    ws.configurations.iter().map(|c| c.name.as_str()).collect()
}

#[test]
fn the_default_configuration_is_an_inline_overlay_merged_before_variants() {
    let ws = Ws::new(&[("stems.yaml", WITH_CONFIGURATIONS)]);
    let r = ws.load();
    assert!(r.diagnostics.is_empty(), "{:?}", r.diagnostics);
    let w = &r.workspace;
    assert_eq!(w.configuration.as_deref(), Some("ci"));
    assert_eq!(w.default_configuration.as_deref(), Some("ci"));
    assert_eq!(configuration_names(w), ["ci", "docker"]);
    assert_eq!(
        w.configurations[1].source,
        ConfigurationSource::File(ws.root.join("configurations/docker.yaml"))
    );
    assert_eq!(w.configurations[0].source, ConfigurationSource::Inline);
    let api = w.stem("api").unwrap();
    assert_eq!(api.variant.as_deref(), Some("slow"));
    assert_eq!(env(w, "api", "FROM"), "configuration");
    assert_eq!(env(w, "api", "SLOW"), "1");
    assert_eq!(env(w, "api", "CI"), "1");
    assert!(!w.stem("web").unwrap().enabled);
    // A configuration's env is ordinary config env, not a local override.
    assert!(api.local_env.is_empty());
    assert_eq!(r.sources, [ws.root.join("stems.yaml")]);
    // Spans of the inline overlay are the root's.
    let at = r
        .spans
        .get(
            &ConfigPath::root()
                .key("stems")
                .key("api")
                .key("env")
                .key("FROM"),
        )
        .unwrap();
    assert_eq!(at.line, 8, "{at}");
}

#[test]
fn a_file_configuration_selected_locally_is_a_source_and_loses_to_the_local_file() {
    let ws = Ws::new(&[
        ("stems.yaml", WITH_CONFIGURATIONS),
        ("configurations/docker.yaml", DOCKER_CONFIGURATION),
        (
            "stems.local.yaml",
            "configuration: docker\nstems:\n  api: { env: { FROM: local } }\n",
        ),
    ]);
    let r = ws.load();
    assert!(r.diagnostics.is_empty(), "{:?}", r.diagnostics);
    let w = &r.workspace;
    assert_eq!(w.configuration.as_deref(), Some("docker"));
    assert_eq!(w.default_configuration.as_deref(), Some("ci"));
    let api = w.stem("api").unwrap();
    assert_eq!(api.variant.as_deref(), Some("docker"));
    assert!(matches!(api.runtime, StemRuntime::Docker(_)));
    assert_eq!(env(w, "api", "FROM"), "local");
    assert_eq!(api.local_env.get("FROM").map(String::as_str), Some("local"));
    assert!(
        w.stem("web").unwrap().enabled,
        "the ci overlay is not applied"
    );
    assert!(api.env.get("CI").is_none());
    assert_eq!(
        r.sources,
        [
            ws.root.join("stems.yaml"),
            ws.root.join("configurations/docker.yaml"),
            ws.root.join("stems.local.yaml"),
        ]
    );
    let at = r
        .spans
        .get(
            &ConfigPath::root()
                .key("stems")
                .key("api")
                .key("env")
                .key("FROM"),
        )
        .unwrap();
    assert_eq!(at.file, ws.root.join("stems.local.yaml"));
}

#[test]
fn the_local_file_overrides_a_variant_chosen_by_the_configuration_and_can_select_none() {
    let ws = Ws::new(&[
        ("stems.yaml", WITH_CONFIGURATIONS),
        ("stems.local.yaml", "stems:\n  api: { variant: local }\n"),
    ]);
    let r = ws.load();
    assert!(r.diagnostics.is_empty(), "{:?}", r.diagnostics);
    let api = r.workspace.stem("api").unwrap();
    assert_eq!(r.workspace.configuration.as_deref(), Some("ci"));
    assert_eq!(api.variant.as_deref(), Some("local"));
    assert_eq!(env(&r.workspace, "api", "FROM"), "configuration");
    assert!(api.env.get("SLOW").is_none());

    for local in ["configuration: none\n", "configuration: ~\n"] {
        let ws = Ws::new(&[
            ("stems.yaml", WITH_CONFIGURATIONS),
            ("stems.local.yaml", local),
        ]);
        let r = ws.load();
        assert!(r.diagnostics.is_empty(), "{:?}", r.diagnostics);
        assert_eq!(r.workspace.configuration, None, "{local}");
        assert_eq!(r.workspace.default_configuration.as_deref(), Some("ci"));
        assert_eq!(env(&r.workspace, "api", "FROM"), "base");
        assert!(r.workspace.stem("web").unwrap().enabled);
        assert_eq!(configuration_names(&r.workspace), ["ci", "docker"]);
    }
}

#[test]
fn an_unknown_configuration_is_a_located_diagnostic_and_the_base_is_used() {
    let ws = Ws::new(&[
        ("stems.yaml", WITH_CONFIGURATIONS),
        ("stems.local.yaml", "# mine\nconfiguration: nope\n"),
    ]);
    let r = ws.load();
    assert_eq!(r.diagnostics.len(), 1, "{:?}", r.diagnostics);
    let d = &r.diagnostics[0];
    assert_eq!(d.code, codes::UNKNOWN_CONFIGURATION);
    assert_eq!(d.path.as_ref().unwrap().to_string(), "configuration");
    let at = d.location.as_ref().unwrap();
    assert_eq!(at.file, ws.root.join("stems.local.yaml"));
    assert_eq!(at.line, 2);
    assert_eq!(
        d.details.as_ref().unwrap()["known"],
        serde_json::json!(["ci", "docker"])
    );
    assert_eq!(r.workspace.configuration, None);
    assert_eq!(env(&r.workspace, "api", "FROM"), "base");

    let ws = Ws::new(&[("stems.yaml", "default_configuration: x\nstems: {}\n")]);
    let r = ws.load();
    assert_eq!(r.diagnostics[0].code, codes::UNKNOWN_CONFIGURATION);
    assert_eq!(
        r.diagnostics[0].path.as_ref().unwrap().to_string(),
        "default_configuration"
    );
    assert_eq!(r.diagnostics[0].location.as_ref().unwrap().line, 1);
}

#[test]
fn a_missing_configuration_file_is_an_error_only_when_selected() {
    let ws = Ws::new(&[("stems.yaml", WITH_CONFIGURATIONS)]);
    assert_eq!(ws.load().workspace.configuration.as_deref(), Some("ci"));
    let ws = Ws::new(&[
        ("stems.yaml", WITH_CONFIGURATIONS),
        ("stems.local.yaml", "configuration: docker\n"),
    ]);
    let e = ws.fail();
    assert_eq!(e.errors.len(), 1, "{e:?}");
    assert_eq!(e.errors[0].code, codes::CONFIGURATION_NOT_FOUND);
    assert_eq!(
        e.errors[0].path.as_ref().unwrap().to_string(),
        "configurations.docker"
    );
    assert_eq!(e.errors[0].location.as_ref().unwrap().line, 10);
    assert!(
        e.errors[0].message.contains("configurations/docker.yaml"),
        "{e}"
    );
}

#[test]
fn configuration_overlays_cannot_include_or_select() {
    let ws = Ws::new(&[
        (
            "stems.yaml",
            "configurations:\n  a: a.yaml\nconfiguration: a\nstems: {}\n",
        ),
        ("a.yaml", "include: [b.yaml]\n"),
        ("b.yaml", ""),
    ]);
    let e = ws.fail();
    assert_eq!(e.errors[0].code, codes::SCHEMA_INVALID);
    assert!(
        e.errors[0].message.contains("`include` is not supported"),
        "{e}"
    );
    assert_eq!(
        e.errors[0].location.as_ref().unwrap().file,
        ws.root.join("a.yaml")
    );

    let ws = Ws::new(&[(
        "stems.yaml",
        "configurations:\n  a: { configuration: b }\n  b: 3\nstems: {}\n",
    )]);
    let e = ws.fail();
    assert_eq!(e.errors[0].code, codes::SCHEMA_INVALID);
    assert!(
        e.errors[0]
            .message
            .contains("expected a string or a mapping, found number `3`"),
        "{e}"
    );
}

// ---------------------------------------------------------------------------
// Notifications (34)
// ---------------------------------------------------------------------------

#[test]
fn notifications_default_when_absent() {
    let ws = Ws::new(&[("stems.yaml", "stems:\n  a: { type: process, command: x }\n")]);
    let r = load(ws.opts()).unwrap();
    let n = &r.workspace.notifications;
    assert!(n.is_default());
    assert!(n.enabled);
    assert_eq!(n.debounce.to_string(), "2s");
    assert_eq!(n.cooldown.to_string(), "30s");
    assert_eq!(n.command, None);
    // Omitted from `show` while default.
    let v = serde_json::to_value(&r.workspace).unwrap();
    assert!(v.get("notifications").is_none());
}

#[test]
fn notifications_override_and_local_file() {
    let ws = Ws::new(&[
        (
            "stems.yaml",
            "notifications: { debounce: 500ms, command: 'echo hi' }\nstems:\n  a: { type: process, command: x }\n",
        ),
        (
            "stems.local.yaml",
            "notifications: { enabled: false, cooldown: 3s }\n",
        ),
    ]);
    let r = load(ws.opts()).unwrap();
    let n = &r.workspace.notifications;
    assert!(!n.enabled);
    assert_eq!(n.debounce.to_string(), "500ms");
    assert_eq!(n.cooldown.to_string(), "3s");
    assert_eq!(n.command.as_deref(), Some("echo hi"));
    let v = serde_json::to_value(&r.workspace).unwrap();
    assert_eq!(v["notifications"]["enabled"], false);
}

#[test]
fn notifications_empty_command_is_none() {
    let ws = Ws::new(&[(
        "stems.yaml",
        "notifications: { command: '  ' }\nstems:\n  a: { type: process, command: x }\n",
    )]);
    let r = load(ws.opts()).unwrap();
    assert_eq!(r.workspace.notifications.command, None);
}

#[test]
fn notifications_bad_duration_is_a_schema_error_with_location() {
    let ws = Ws::new(&[(
        "stems.yaml",
        "name: n\nnotifications:\n  debounce: soon\nstems:\n  a: { type: process, command: x }\n",
    )]);
    let e = load(ws.opts()).unwrap_err();
    let d = &e.errors[0];
    assert_eq!(d.code, codes::SCHEMA_INVALID);
    assert_eq!(
        d.path.as_ref().unwrap().to_string(),
        "notifications.debounce"
    );
    assert!(d.message.contains("soon"), "{}", d.message);
    let loc = d.location.as_ref().unwrap();
    assert_eq!(loc.line, 3);
}

#[test]
fn notifications_unknown_field_is_rejected() {
    let ws = Ws::new(&[(
        "stems.yaml",
        "notifications: { sound: true }\nstems:\n  a: { type: process, command: x }\n",
    )]);
    let e = load(ws.opts()).unwrap_err();
    assert_eq!(e.errors[0].code, codes::SCHEMA_INVALID);
    assert!(
        e.errors[0].message.contains("sound"),
        "{}",
        e.errors[0].message
    );
}

#[test]
fn env_files_accept_paths_and_required_false_entries() {
    let ws = Ws::new(&[(
        "stems.yaml",
        r#"
schema_version: 1
name: demo
stems:
  api:
    type: process
    command: run
    env_files:
      - env/api.env
      - { path: env/api.local.env, required: false }
      - { path: env/also.env, required: true }
  cache:
    type: compose
    file: compose.yml
    inject_env: true
"#,
    )]);
    let r = ws.load();
    let api = r.workspace.stem("api").unwrap();
    let got: Vec<(PathBuf, bool)> = api
        .env_files
        .iter()
        .map(|f| (f.path.clone(), f.required))
        .collect();
    assert_eq!(
        got,
        vec![
            (ws.root.join("env/api.env"), true),
            (ws.root.join("env/api.local.env"), false),
            (ws.root.join("env/also.env"), true),
        ]
    );
    // `stems show` keeps the plain form for required files.
    let json = serde_json::to_value(&api.env_files).unwrap();
    assert_eq!(
        json,
        serde_json::json!([
            ws.root.join("env/api.env"),
            { "path": ws.root.join("env/api.local.env"), "required": false },
            ws.root.join("env/also.env"),
        ])
    );
    let back: Vec<stems_config::EnvFile> = serde_json::from_value(json).unwrap();
    assert_eq!(back, api.env_files);
    let StemRuntime::Compose(c) = &r.workspace.stem("cache").unwrap().runtime else {
        panic!("compose");
    };
    assert!(c.inject_env);
    assert!(r.diagnostics.is_empty(), "{:?}", r.diagnostics);
}

#[test]
fn env_file_entries_reject_unknown_keys_and_inject_env_is_compose_only() {
    let ws = Ws::new(&[(
        "stems.yaml",
        r#"
schema_version: 1
name: demo
stems:
  api:
    type: process
    command: run
    env_files: [{ path: a.env, optional: true }]
"#,
    )]);
    let e = ws.fail();
    assert!(format!("{e}").contains("optional"), "{e}");
    let ws = Ws::new(&[(
        "stems.yaml",
        r#"
schema_version: 1
name: demo
stems:
  api:
    type: process
    command: run
    inject_env: true
"#,
    )]);
    let r = load(ws.opts());
    let text = match r {
        Ok(r) => format!("{:?}", r.diagnostics),
        Err(e) => format!("{e}"),
    };
    assert!(text.contains("inject_env"), "{text}");
}

// 39: `null` removes an inherited key in every layer (a variant, an
// include, stems.local.yaml), including script and env entries, which the
// typed per-file check would otherwise reject.
#[test]
fn null_removes_inherited_scripts_and_env_in_any_layer() {
    let ws = Ws::new(&[
        (
            "stems.yaml",
            "schema_version: 1\nname: n\ninclude: [more.yaml]\nstems:\n  api:\n    type: process\n    command: x\n    env: { A: '1', B: '2', C: '3' }\n    scripts: { setup: echo s, seed: echo d }\n    variant: bare\n    variants:\n      bare:\n        scripts: { setup: ~ }\n        env: { A: ~ }\n",
        ),
        (
            "more.yaml",
            "stems:\n  db:\n    type: process\n    command: y\n    env: { X: ~ }\n",
        ),
        (
            "stems.local.yaml",
            "stems:\n  api:\n    env: { B: ~ }\n    health: ~\n",
        ),
    ]);
    let r = ws.load();
    let api = r.workspace.stem("api").unwrap();
    assert!(
        !api.scripts.contains_key("setup"),
        "{:?}",
        api.scripts.keys()
    );
    assert!(api.scripts.contains_key("seed"));
    assert_eq!(api.env.keys().collect::<Vec<_>>(), ["C"]);
    assert!(!api.local_env.contains_key("B"));
    let from = &api.inherited_from;
    assert_eq!(from["scripts.setup"], "removed");
    assert_eq!(from["scripts.seed"], "base");
    assert_eq!(from["env.A"], "removed");
    assert_eq!(from["env.B"], "removed");
    assert_eq!(from["env.C"], "base");
    assert_eq!(from["command"], "base");
    // A `null` with nothing below it removes nothing: not listed (the
    // default applies).
    assert!(!from.contains_key("health"), "{from:?}");
    // A `null` in an included file with no value below it: not listed either.
    let db = r.workspace.stem("db").unwrap();
    assert!(db.env.is_empty());
    assert!(
        !db.inherited_from.contains_key("env.X"),
        "{:?}",
        db.inherited_from
    );
}

#[test]
fn a_null_file_still_reports_its_other_schema_errors() {
    let ws = Ws::new(&[(
        "stems.yaml",
        "schema_version: 1\nname: n\nstems:\n  api:\n    type: process\n    env: { A: ~ }\n    imag: x\n",
    )]);
    let e = ws.fail();
    let d = &e.errors[0];
    assert_eq!(d.code, codes::SCHEMA_INVALID);
    assert_eq!(d.path.as_ref().unwrap().to_string(), "stems.api", "{d:?}");
    assert!(d.message.contains("imag"), "{d:?}");
    assert_eq!(d.location.as_ref().unwrap().line, 4, "{d:?}");
}

#[test]
fn show_variant_overrides_the_selection_for_one_stem() {
    let ws = Ws::new(&[(
        "stems.yaml",
        "schema_version: 1\nname: n\nstems:\n  api:\n    type: process\n    command: x\n    variants:\n      d: { type: docker, image: i }\n",
    )]);
    let over = std::collections::BTreeMap::from([("api".to_string(), "d".to_string())]);
    let r = stems_config::load_with_variants(ws.opts(), &over).unwrap();
    let api = r.workspace.stem("api").unwrap();
    assert_eq!(api.variant.as_deref(), Some("d"));
    assert_eq!(api.inherited_from["type"], "variant");
    assert_eq!(api.inherited_from["image"], "variant");
    assert!(!api.inherited_from.contains_key("command"));
    let plain = ws.load();
    assert_eq!(
        plain.workspace.stem("api").unwrap().variant.as_deref(),
        Some("local")
    );
    // Variants alone are enough to list `inherited_from` (all `base`).
    assert_eq!(
        plain.workspace.stem("api").unwrap().inherited_from["command"],
        "base"
    );
}

#[test]
fn enabled_accepts_bools_and_substituted_strings() {
    let ws = Ws::new(&[(
        "stems.yaml",
        "stems:\n  a: { type: process, command: x, enabled: \"${env.SECRET}\" }\n  b: { type: process, command: x, enabled: \"${env.WITH_SEARCH}\" }\n  c: { type: process, command: x, enabled: 'Yes' }\n  d: { type: process, command: x, enabled: 'off' }\n  e: { type: process, command: x, enabled: 1 }\n  f: { type: process, command: x, enabled: false }\n  g: { type: process, command: x, enabled: \"${env.HOME}\" }\n",
    )]);
    let r = ws.load();
    let enabled = |n: &str| r.workspace.stem(n).unwrap().enabled;
    // `s3cret` is not a truthy spelling: SCHEMA_INVALID, default kept.
    assert!(enabled("a"));
    // Unset: false, no UNRESOLVED_VARIABLE, the variable recorded.
    assert!(!enabled("b"));
    let t = r
        .workspace
        .stem("b")
        .unwrap()
        .enabled_template
        .clone()
        .unwrap();
    assert_eq!(t.text, "${env.WITH_SEARCH}");
    assert_eq!(t.unset, ["WITH_SEARCH"]);
    assert!(enabled("c"));
    assert!(!enabled("d"));
    assert!(enabled("e"));
    assert!(!enabled("f"));
    assert!(r.workspace.stem("f").unwrap().enabled_template.is_none());
    let codes: Vec<(&str, String)> = r
        .diagnostics
        .iter()
        .map(|d| (d.code.as_str(), d.path.as_ref().unwrap().to_string()))
        .collect();
    assert_eq!(
        codes,
        [
            (codes::SCHEMA_INVALID, "stems.a.enabled".to_string()),
            (codes::SCHEMA_INVALID, "stems.g.enabled".to_string()),
        ]
    );
}

#[test]
fn enabled_maybe_is_schema_invalid_and_if_disabled_parses() {
    let ws = Ws::new(&[(
        "stems.yaml",
        "stems:\n  s: { type: process, command: x, enabled: maybe }\n  a:\n    type: process\n    command: x\n    depends_on: [{ stem: s, if_disabled: skip }, s]\n",
    )]);
    let r = ws.load();
    assert_eq!(r.diagnostics.len(), 1);
    assert_eq!(r.diagnostics[0].code, codes::SCHEMA_INVALID);
    assert!(r.diagnostics[0].message.contains("got `maybe`"));
    let deps = &r.workspace.stem("a").unwrap().depends_on;
    assert_eq!(deps[0].if_disabled, stems_config::IfDisabled::Skip);
    // `start` is the default (51).
    assert_eq!(deps[1].if_disabled, stems_config::IfDisabled::Start);
}

// ---------------------------------------------------------------------------
// Build secrets and allow_read (44)
// ---------------------------------------------------------------------------

#[test]
fn build_secrets_allow_read_and_the_compose_object_form() {
    let ws = Ws::new(&[(
        "stems.yaml",
        "stems:\n  d:\n    type: docker\n    build:\n      context: .\n      dockerfile: \"${workspace.root}/../infra/Dockerfile\"\n      secrets:\n        - { id: adc, file: secrets/adc.json }\n        - { id: tok, env: NPM_TOKEN }\n      allow_read: [\"${workspace.root}/../infra\", relative/path]\n  c:\n    type: compose\n    file: compose.yml\n    build:\n      services: [c, migrate]\n      before_setup: true\n      secrets: [{ id: adc, file: /abs/adc.json }]\n  plain: { type: compose, file: compose.yml, build: false }\n",
    )]);
    let r = ws.load();
    assert!(r.diagnostics.is_empty(), "{:?}", r.diagnostics);
    let root = r.workspace.root.clone();
    let StemRuntime::Docker(d) = &r.workspace.stem("d").unwrap().runtime else {
        panic!()
    };
    let b = d.build.as_ref().unwrap();
    assert_eq!(b.secrets[0].id, "adc");
    assert_eq!(
        b.secrets[0].source,
        stems_config::SecretSource::File(root.join("secrets/adc.json"))
    );
    assert_eq!(
        b.secrets[1].source,
        stems_config::SecretSource::Env("NPM_TOKEN".into())
    );
    // Absolute paths are normalised; anything else is kept for validate.
    assert_eq!(
        b.allow_read,
        [
            stems_config::normalize(&root.join("../infra")),
            PathBuf::from("relative/path")
        ]
    );
    let StemRuntime::Compose(c) = &r.workspace.stem("c").unwrap().runtime else {
        panic!()
    };
    assert!(c.build, "the object form builds");
    assert_eq!(c.build_options.services, ["c", "migrate"]);
    assert!(c.build_options.before_setup);
    assert_eq!(c.build_options.secrets.len(), 1);
    let StemRuntime::Compose(p) = &r.workspace.stem("plain").unwrap().runtime else {
        panic!()
    };
    assert!(!p.build && p.build_options.is_plain());
    // `show`: the bool form serialises as before; a secret as `{id, file}`.
    let v = serde_json::to_value(&r.workspace).unwrap();
    assert!(v["stems"]["plain"].get("build_options").is_none());
    assert!(v["stems"]["plain"]["build"].is_boolean());
    assert_eq!(v["stems"]["d"]["build"]["secrets"][1]["env"], "NPM_TOKEN");
    assert_eq!(v["stems"]["c"]["build"]["before_setup"], true);
    let json = serde_json::to_string(&r.workspace).unwrap();
    let back: Workspace = serde_json::from_str(&json).unwrap();
    assert_eq!(back, r.workspace);
}

#[test]
fn build_keys_of_the_wrong_stem_type_and_secret_shape_are_schema_invalid() {
    let ws = Ws::new(&[(
        "stems.yaml",
        "stems:\n  d:\n    type: docker\n    build: { context: ., services: [d], secrets: [{ id: a, file: f, env: E }, { id: b }] }\n  c: { type: compose, file: compose.yml, build: { context: ., secrets: [{ id: x, file: f }] } }\n  p: { type: process, command: x, build: { before_setup: true } }\n",
    )]);
    let r = ws.load();
    let paths: Vec<String> = r
        .diagnostics
        .iter()
        .map(|d| format!("{} {}", d.code, d.path.as_ref().unwrap()))
        .collect();
    assert_eq!(
        paths,
        [
            "SCHEMA_INVALID stems.d.build.services",
            "SCHEMA_INVALID stems.d.build.secrets[0]",
            "SCHEMA_INVALID stems.d.build.secrets[1]",
            "SCHEMA_INVALID stems.c.build",
            "SCHEMA_INVALID stems.p.build",
        ]
    );
    // A process stem builds with its `build` script (`when:`), not `build:`.
    let p = r.diagnostics.last().unwrap();
    assert!(
        p.hint.as_deref().is_some_and(|h| h.contains("build.when")),
        "{p:?}"
    );
}

#[test]
fn before_setup_on_a_docker_stem_resolves() {
    // 51: a docker stem may build its image before `setup` too.
    let ws = Ws::new(&[(
        "stems.yaml",
        "stems:\n  d: { type: docker, build: { context: ., before_setup: true } }\n  e: { type: docker, build: { context: . } }\n",
    )]);
    let r = ws.load();
    assert!(r.diagnostics.is_empty(), "{:?}", r.diagnostics);
    let build = |n: &str| match &r.workspace.stem(n).unwrap().runtime {
        StemRuntime::Docker(d) => d.build.clone().unwrap(),
        _ => panic!(),
    };
    assert!(build("d").before_setup);
    assert!(!build("e").before_setup);
    let v = serde_json::to_value(&r.workspace).unwrap();
    assert_eq!(v["stems"]["d"]["build"]["before_setup"], true);
    assert!(v["stems"]["e"]["build"].get("before_setup").is_none());
}

// ---------------------------------------------------------------------------
// Workspace `health:` defaults and `health.healthy_interval`
// ---------------------------------------------------------------------------

const HEALTH_DEFAULTS: &str = r#"
health: { interval: 500ms, healthy_interval: 30s, timeout: 3s, retries: 5, start_period: 4s, start_timeout: 90s }
stems:
  own:
    type: process
    command: x
    health: { type: tcp, port: 1, interval: 100ms, healthy_interval: 10s, timeout: 200ms, retries: 1, start_period: 1s, start_timeout: 7s }
  partial:
    type: process
    command: x
    health: { type: tcp, port: 2, retries: 2 }
  bare:
    type: process
    command: x
  db:
    type: docker
    image: postgres:16
  ext:
    type: external
    health: { type: tcp, port: 3 }
  unchecked:
    type: external
"#;

#[test]
fn health_cadence_is_stem_then_workspace_then_built_in() {
    use stems_config::Dur;
    let ms = Dur::from_millis;
    let s = Dur::from_secs;
    let ws = Ws::new(&[("stems.yaml", HEALTH_DEFAULTS)]);
    let r = ws.load();
    assert!(r.diagnostics.is_empty(), "{:?}", r.diagnostics);
    let h = |n: &str| r.workspace.stem(n).unwrap().health.clone().unwrap();
    // The stem's own fields win.
    let own = h("own");
    assert_eq!(
        (own.interval, own.healthy_interval, own.timeout),
        (ms(100), Some(s(10)), ms(200))
    );
    assert_eq!(
        (own.retries, own.start_period, own.start_timeout),
        (1, s(1), s(7))
    );
    // Field by field: what the stem leaves unset comes from the workspace.
    let partial = h("partial");
    assert_eq!(partial.retries, 2);
    assert_eq!(
        (partial.interval, partial.healthy_interval, partial.timeout),
        (ms(500), Some(s(30)), s(3))
    );
    assert_eq!((partial.start_period, partial.start_timeout), (s(4), s(90)));
    // No `health:` at all: the default probe of the kind, workspace cadence.
    for (name, kind) in [("bare", "process"), ("db", "docker")] {
        let x = h(name);
        assert_eq!(serde_json::to_value(x.kind).unwrap(), kind, "{name}");
        assert_eq!(
            (x.interval, x.healthy_interval, x.timeout, x.retries),
            (ms(500), Some(s(30)), s(3), 5),
            "{name}"
        );
        assert_eq!((x.start_period, x.start_timeout), (s(4), s(90)), "{name}");
    }
    // An external stem with a check too; one without stays unchecked.
    let ext = h("ext");
    assert_eq!((ext.interval, ext.healthy_interval), (ms(500), Some(s(30))));
    assert!(r.workspace.stem("unchecked").unwrap().health.is_none());
}

#[test]
fn without_a_workspace_health_block_the_built_in_defaults_apply() {
    use stems_config::Dur;
    let ws = Ws::new(&[(
        "stems.yaml",
        "stems:\n  a: { type: process, command: x }\n  b: { type: process, command: x, health: { type: tcp, port: 1, healthy_interval: 1s } }\n",
    )]);
    let r = ws.load();
    let a = r.workspace.stem("a").unwrap().health.clone().unwrap();
    assert_eq!(a.interval, Dur::from_secs(2));
    assert_eq!(a.healthy_interval, None);
    assert_eq!((a.timeout, a.retries), (Dur::from_secs(1), 3));
    // Unset, `healthy_interval` is not in the resolved JSON; shorter than
    // `interval` is allowed.
    let v = serde_json::to_value(&r.workspace).unwrap();
    assert!(v["stems"]["a"]["health"].get("healthy_interval").is_none());
    assert_eq!(v["stems"]["b"]["health"]["healthy_interval"], "1s");
    assert!(r.diagnostics.is_empty(), "{:?}", r.diagnostics);
}

#[test]
fn workspace_health_defaults_merge_from_the_local_file_and_a_configuration() {
    use stems_config::Dur;
    let base = "health: { interval: 500ms, retries: 5 }\nconfigurations:\n  quiet: { health: { healthy_interval: 1m, retries: 9 } }\nstems:\n  a: { type: process, command: x }\n  b: { type: process, command: x, health: { type: tcp, port: 1, healthy_interval: 5s } }\n";
    // The local overlay adds a field and keeps the others; a stem's own
    // value still wins; `~` removes a field (back to the built-in default).
    let ws = Ws::new(&[
        ("stems.yaml", base),
        (
            "stems.local.yaml",
            "health: { healthy_interval: 30s, retries: ~ }\n",
        ),
    ]);
    let r = ws.load();
    let h = |r: &Resolved, n: &str| r.workspace.stem(n).unwrap().health.clone().unwrap();
    let a = h(&r, "a");
    assert_eq!(a.interval, Dur::from_millis(500));
    assert_eq!(a.healthy_interval, Some(Dur::from_secs(30)));
    assert_eq!(a.retries, 3);
    assert_eq!(h(&r, "b").healthy_interval, Some(Dur::from_secs(5)));
    // A configuration sets it too; the local file wins over it.
    let ws = Ws::new(&[
        ("stems.yaml", base),
        ("stems.local.yaml", "configuration: quiet\n"),
    ]);
    let r = ws.load();
    let a = h(&r, "a");
    assert_eq!(a.healthy_interval, Some(Dur::from_secs(60)));
    assert_eq!((a.interval, a.retries), (Dur::from_millis(500), 9));
    let ws = Ws::new(&[
        ("stems.yaml", base),
        (
            "stems.local.yaml",
            "configuration: quiet\nhealth: { healthy_interval: 2m }\n",
        ),
    ]);
    let a = h(&ws.load(), "a");
    assert_eq!(a.healthy_interval, Some(Dur::from_secs(120)));
    assert_eq!(a.retries, 9);
}

#[test]
fn workspace_health_defaults_come_through_include_and_extends() {
    use stems_config::Dur;
    let ws = Ws::new(&[
        (
            "stems.yaml",
            "extends: base.yaml\ninclude: [more.yaml]\nhealth: { retries: 7 }\nstems:\n  a: { type: process, command: x }\n",
        ),
        ("base.yaml", "health: { interval: 250ms, retries: 1 }\n"),
        ("more.yaml", "health: { healthy_interval: 20s }\n"),
    ]);
    let a = ws
        .load()
        .workspace
        .stem("a")
        .unwrap()
        .health
        .clone()
        .unwrap();
    assert_eq!(a.interval, Dur::from_millis(250));
    assert_eq!(a.healthy_interval, Some(Dur::from_secs(20)));
    assert_eq!(a.retries, 7);
}

#[test]
fn workspace_health_rejects_unknown_and_probe_keys() {
    for (yaml, key) in [
        ("health: { intervall: 5s }", "intervall"),
        // Only cadence and thresholds: a probe is a stem's own business.
        ("health: { type: tcp }", "type"),
        ("health: { url: 'http://x' }", "url"),
    ] {
        let ws = Ws::new(&[(
            "stems.yaml",
            &*format!("{yaml}\nstems:\n  a: {{ type: process, command: x }}\n"),
        )]);
        let e = load(ws.opts()).unwrap_err();
        assert_eq!(e.errors[0].code, codes::SCHEMA_INVALID, "{yaml}");
        assert!(
            e.errors[0].message.contains(key),
            "{yaml}: {}",
            e.errors[0].message
        );
    }
    // Type errors too.
    let ws = Ws::new(&[(
        "stems.yaml",
        "stems:\n  a: { type: process, command: x, health: { healthy_interval: soon } }\n",
    )]);
    let e = load(ws.opts()).unwrap_err();
    assert_eq!(e.errors[0].code, codes::SCHEMA_INVALID);
    assert_eq!(
        e.errors[0].path.as_ref().unwrap().to_string(),
        "stems.a.health"
    );
}

#[test]
fn a_variant_sets_healthy_interval_and_inherits_the_workspace_defaults() {
    use stems_config::Dur;
    let ws = Ws::new(&[(
        "stems.yaml",
        "health: { healthy_interval: 30s, retries: 6 }\nstems:\n  a:\n    type: process\n    command: x\n    health: { type: tcp, port: 1, interval: 1s }\n    variant: quiet\n    variants:\n      quiet: { health: { healthy_interval: 2m } }\n      plain: { env: { A: '1' } }\n",
    )]);
    let a = ws.load().workspace.stem("a").unwrap().clone();
    let h = a.health.unwrap();
    assert_eq!(h.interval, Dur::from_secs(1));
    assert_eq!(h.healthy_interval, Some(Dur::from_secs(120)));
    assert_eq!(h.retries, 6);
    let ws = Ws::new(&[(
        "stems.yaml",
        "health: { healthy_interval: 30s }\nstems:\n  a:\n    type: process\n    command: x\n    variant: plain\n    variants:\n      quiet: { health: { healthy_interval: 2m } }\n      plain: { env: { A: '1' } }\n",
    )]);
    let h = ws
        .load()
        .workspace
        .stem("a")
        .unwrap()
        .health
        .clone()
        .unwrap();
    assert_eq!(h.healthy_interval, Some(Dur::from_secs(30)));
}
