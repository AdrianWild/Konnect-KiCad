//! End-to-end checks for the extended kicad-cli surface, against a real
//! kicad-cli and through the shipped binary's MCP boundary.
//!
//! Covers what a mocked CLI cannot prove: that kicad-cli accepts every flag
//! Konnect builds, writes the artifact Konnect reports, and that refusals
//! happen before anything is written.
//!
//! Requires kicad-cli 10, so every test is `#[ignore]`:
//!
//!     cargo test -p konnect --test e2e_cli_extensions -- --ignored --nocapture

use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

struct Mcp {
    child: Child,
    stdin: ChildStdin,
    reader: BufReader<ChildStdout>,
    next_id: i64,
}

fn find_kicad_cli() -> String {
    if let Ok(path) = std::env::var("KICAD_CLI") {
        if Path::new(&path).exists() {
            return path;
        }
    }
    let candidates: &[&str] = if cfg!(windows) {
        &[
            r"C:\KiCad\10.0\bin\kicad-cli.exe",
            r"C:\Program Files\KiCad\10.0\bin\kicad-cli.exe",
        ]
    } else if cfg!(target_os = "macos") {
        &["/Applications/KiCad/KiCad.app/Contents/MacOS/kicad-cli"]
    } else {
        &["/usr/bin/kicad-cli", "/usr/local/bin/kicad-cli"]
    };
    candidates
        .iter()
        .find(|candidate| Path::new(candidate).exists())
        .map(|candidate| candidate.to_string())
        .expect("kicad-cli not found — set KICAD_CLI or install KiCad 10 (this test is e2e-only)")
}

impl Mcp {
    fn spawn(toolsets: &[&str]) -> Self {
        Self::spawn_in(None, toolsets)
    }

    /// As [`Mcp::spawn`], with the server started in `working_dir` so a test
    /// can pass paths relative to it.
    fn spawn_in(working_dir: Option<&Path>, toolsets: &[&str]) -> Self {
        let mut config = tempfile::Builder::new().suffix(".json").tempfile().unwrap();
        write!(config, "{}", json!({ "kicad_cli": find_kicad_cli() })).unwrap();
        config.flush().unwrap();
        let (_persist, config_path) = config.keep().unwrap();

        let mut command = Command::new(env!("CARGO_BIN_EXE_konnect"));
        if let Some(dir) = working_dir {
            command.current_dir(dir);
        }
        let mut child = command
            .arg("--config")
            .arg(&config_path)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let stdin = child.stdin.take().unwrap();
        let reader = BufReader::new(child.stdout.take().unwrap());
        let mut mcp = Mcp {
            child,
            stdin,
            reader,
            next_id: 1,
        };
        mcp.request(
            "initialize",
            json!({
                "protocolVersion": "2025-06-18", "capabilities": {},
                "clientInfo": { "name": "e2e", "version": "0" }
            }),
        );
        for toolset in toolsets {
            mcp.ok("load_toolset", json!({ "name": toolset }));
        }
        mcp
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        writeln!(
            self.stdin,
            "{}",
            json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params })
        )
        .unwrap();
        self.stdin.flush().unwrap();
        loop {
            let mut line = String::new();
            assert!(self.reader.read_line(&mut line).unwrap() > 0, "server died");
            let value: Value = serde_json::from_str(line.trim()).unwrap();
            if value.get("id").and_then(Value::as_i64) == Some(id) {
                return value;
            }
        }
    }

    fn call(&mut self, name: &str, args: Value) -> Value {
        self.request("tools/call", json!({ "name": name, "arguments": args }))["result"].clone()
    }

    /// A call that must succeed; returns the parsed JSON body.
    fn ok(&mut self, name: &str, args: Value) -> Value {
        let result = self.call(name, args);
        assert_ne!(
            result["isError"],
            json!(true),
            "tool {name} failed: {}",
            result["content"][0]["text"].as_str().unwrap_or("?")
        );
        serde_json::from_str(result["content"][0]["text"].as_str().unwrap_or("{}"))
            .unwrap_or(Value::Null)
    }

    /// A call that must be refused; returns the error text.
    fn refused(&mut self, name: &str, args: Value) -> String {
        let response = self.request("tools/call", json!({ "name": name, "arguments": args }));
        if let Some(error) = response.get("error") {
            return error.to_string();
        }
        let result = &response["result"];
        assert_eq!(
            result["isError"],
            json!(true),
            "tool {name} was expected to refuse but returned: {result}"
        );
        result["content"][0]["text"]
            .as_str()
            .unwrap_or("")
            .to_string()
    }
}

impl Drop for Mcp {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// A real KiCad demo board with through-hole parts, so drill and copper
/// exports have something to write.
fn drilled_board(dir: &Path) -> PathBuf {
    let board = dir.join("board.kicad_pcb");
    std::fs::copy(
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../konnect-sexp/tests/fixtures/pic_programmer.kicad_pcb"),
        &board,
    )
    .unwrap();
    board
}

fn fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../konnect-core/tests/fixtures")
        .join(name)
}

/// A private copy of a fixture board, so kicad-cli's side files (`.kicad_prl`,
/// DRC reports) never land in the repository.
fn board_copy(dir: &Path, fixture_name: &str) -> PathBuf {
    let board = dir.join("board.kicad_pcb");
    std::fs::copy(fixture(fixture_name), &board).unwrap();
    board
}

fn s(path: &Path) -> String {
    path.to_string_lossy().to_string()
}

fn names(body: &Value) -> Vec<String> {
    body["files"]
        .as_array()
        .map(|files| {
            files
                .iter()
                .filter_map(|file| file.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default()
}

const EAGLE_BOARD: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<!DOCTYPE eagle SYSTEM "eagle.dtd">
<eagle version="7.7.0">
<drawing>
<settings><setting alwaysvectorfont="no"/><setting verticaltext="up"/></settings>
<grid distance="0.05" unitdist="inch" unit="inch" style="lines" multiple="1" display="no" altdistance="0.025" altunitdist="inch" altunit="inch"/>
<layers>
<layer number="1" name="Top" color="4" fill="1" visible="yes" active="yes"/>
<layer number="16" name="Bottom" color="1" fill="1" visible="yes" active="yes"/>
<layer number="17" name="Pads" color="2" fill="1" visible="yes" active="yes"/>
<layer number="18" name="Vias" color="2" fill="1" visible="yes" active="yes"/>
<layer number="20" name="Dimension" color="15" fill="1" visible="yes" active="yes"/>
<layer number="21" name="tPlace" color="7" fill="1" visible="yes" active="yes"/>
</layers>
<board>
<plain>
<wire x1="0" y1="0" x2="20" y2="0" width="0.1" layer="20"/>
<wire x1="20" y1="0" x2="20" y2="10" width="0.1" layer="20"/>
<wire x1="20" y1="10" x2="0" y2="10" width="0.1" layer="20"/>
<wire x1="0" y1="10" x2="0" y2="0" width="0.1" layer="20"/>
</plain>
<libraries>
<library name="mini">
<packages>
<package name="R0603">
<smd name="1" x="-0.85" y="0" dx="1" dy="1.1" layer="1"/>
<smd name="2" x="0.85" y="0" dx="1" dy="1.1" layer="1"/>
</package>
</packages>
</library>
</libraries>
<attributes/><variantdefs/>
<classes><class number="0" name="default" width="0" drill="0"/></classes>
<designrules name="default"/>
<autorouter/>
<elements>
<element name="R1" library="mini" package="R0603" value="10k" x="5" y="5"/>
<element name="R2" library="mini" package="R0603" value="1k" x="12" y="5"/>
</elements>
<signals>
<signal name="N1">
<contactref element="R1" pad="2"/>
<contactref element="R2" pad="1"/>
<wire x1="5.85" y1="5" x2="11.15" y2="5" width="0.25" layer="1"/>
</signal>
</signals>
</board>
</drawing>
</eagle>
"#;

#[test]
#[ignore = "requires kicad-cli; run via e2e workflow"]
fn three_d_export_formats_options_and_refusals() {
    let dir = tempfile::tempdir().unwrap();
    let board = drilled_board(dir.path());
    let mut mcp = Mcp::spawn(&["pcb_export"]);

    // STEP with copper geometry, over a stale file that must be replaced.
    let step = dir.path().join("board.step");
    std::fs::write(&step, "stale, not a STEP file").unwrap();
    let body = mcp.ok(
        "export_3d",
        json!({
            "board": s(&board), "output": s(&step), "format": "step",
            "include_tracks": true, "include_pads": true, "include_zones": true,
            "include_inner_copper": true, "origin": "drill", "exclude_dnp": true
        }),
    );
    assert_eq!(body["format"], "step", "{body}");
    let text = std::fs::read_to_string(&step).unwrap();
    assert!(
        text.starts_with("ISO-10303-21"),
        "stale file was not replaced"
    );
    assert_eq!(body["bytes"].as_u64().unwrap(), text.len() as u64);
    let options = body["kicad_cli_options"].to_string();
    for flag in [
        "--include-tracks",
        "--include-inner-copper",
        "--drill-origin",
        "--no-dnp",
    ] {
        assert!(options.contains(flag), "{flag} missing from {options}");
    }

    // The formats the schema did not advertise before.
    for (format, file, magic) in [
        ("glb", "board.glb", &b"glTF"[..]),
        ("stl", "board.stl", &b""[..]),
        ("vrml", "board.wrl", &b"#VRML"[..]),
        ("brep", "board.brep", &b""[..]),
        ("ply", "board.ply", &b"ply"[..]),
        ("stpz", "board.stpz", &b""[..]),
        ("xao", "board.xao", &b""[..]),
    ] {
        let output = dir.path().join(file);
        let body = mcp.ok(
            "export_3d",
            json!({ "board": s(&board), "output": s(&output), "format": format, "board_only": format != "vrml" }),
        );
        assert_eq!(body["success"], true, "{format}: {body}");
        let bytes = std::fs::read(&output).unwrap_or_else(|_| panic!("{format} was not written"));
        assert!(!bytes.is_empty(), "{format} is empty");
        assert!(
            bytes.starts_with(magic),
            "{format} has an unexpected header"
        );
    }

    // VRML has no geometry options: refuse rather than silently export all.
    let refused_output = dir.path().join("refused.wrl");
    let refusal = mcp.refused(
        "export_3d",
        json!({ "board": s(&board), "output": s(&refused_output), "format": "vrml", "board_only": true }),
    );
    assert!(refusal.contains("board_only"), "{refusal}");
    assert!(!refused_output.exists(), "a refused export wrote a file");

    let refusal = mcp.refused(
        "export_3d",
        json!({ "board": s(&board), "output": s(&refused_output), "format": "obj" }),
    );
    assert!(refusal.contains("format"), "{refusal}");
    let refusal = mcp.refused(
        "export_3d",
        json!({ "board": s(&board), "output": s(&refused_output), "origin": "user" }),
    );
    assert!(refusal.contains("user_origin"), "{refusal}");
    assert!(!refused_output.exists());
}

#[test]
#[ignore = "requires kicad-cli; run via e2e workflow"]
fn board_render_camera_options_change_the_image() {
    let dir = tempfile::tempdir().unwrap();
    let board = board_copy(dir.path(), "drc_ownership_j1.kicad_pcb");
    let mut mcp = Mcp::spawn(&["pcb_components"]);

    let mut render = |args: Value| -> String {
        let result = mcp.call("get_board_2d_view", args);
        assert_ne!(result["isError"], json!(true), "{result}");
        let image = &result["content"][0];
        assert_eq!(image["mimeType"], "image/png", "{image}");
        let data = image["data"].as_str().unwrap().to_string();
        // PNG signature, base64: iVBORw0KGgo
        assert!(data.starts_with("iVBORw0KGgo"), "not a PNG");
        data
    };
    let top = render(json!({ "board": s(&board), "width": 320, "height": 240 }));
    let isometric = render(json!({
        "board": s(&board), "width": 320, "height": 240,
        "side": "bottom", "rotate": [-45, 0, 45], "zoom": 1.5,
        "perspective": true, "background": "opaque"
    }));
    assert_ne!(top, isometric, "camera options did not change the render");

    // Nothing may be left beside the board (the old implementation wrote
    // `<board>.render.png` there).
    assert!(!board.with_extension("render.png").exists());

    let refusal = mcp.refused(
        "get_board_2d_view",
        json!({ "board": s(&board), "side": "underneath" }),
    );
    assert!(refusal.contains("side"), "{refusal}");
}

#[test]
#[ignore = "requires kicad-cli; run via e2e workflow"]
fn drill_export_formats_map_and_report() {
    let dir = tempfile::tempdir().unwrap();
    let board = drilled_board(dir.path());
    let mut mcp = Mcp::spawn(&["pcb_export"]);

    let excellon = dir.path().join("excellon");
    let body = mcp.ok(
        "export_drill",
        json!({
            "board": s(&board), "output_dir": s(&excellon),
            "generate_map": true, "map_format": "svg", "generate_report": true,
            "units": "mm", "zeros_format": "decimal"
        }),
    );
    let files = names(&body);
    assert!(files.contains(&"board-PTH.drl".to_string()), "{files:?}");
    assert!(files.contains(&"board-NPTH.drl".to_string()), "{files:?}");
    assert!(
        files.iter().any(|file| file.ends_with("-drl_map.svg")),
        "{files:?}"
    );
    assert!(
        files.contains(&"board-drill-report.rpt".to_string()),
        "{files:?}"
    );
    for file in &files {
        let size = std::fs::metadata(excellon.join(file)).unwrap().len();
        assert!(size > 0, "{file} is empty");
    }
    // No staging directory may be left behind in the destination.
    let leftovers: Vec<_> = std::fs::read_dir(&excellon)
        .unwrap()
        .flatten()
        .filter(|entry| entry.file_name().to_string_lossy().starts_with(".konnect"))
        .collect();
    assert!(leftovers.is_empty(), "staging directory left behind");
    let drl = std::fs::read_to_string(excellon.join("board-PTH.drl")).unwrap();
    assert!(drl.contains("METRIC"), "units were not applied");
    assert!(drl.contains("\nT1\n"), "no drill hits were written");
    let report = std::fs::read_to_string(excellon.join("board-drill-report.rpt")).unwrap();
    assert!(report.contains("Drill report"), "{report}");

    let mixed = dir.path().join("mixed");
    let body = mcp.ok(
        "export_drill",
        json!({ "board": s(&board), "output_dir": s(&mixed), "separate_plated": false, "units": "in" }),
    );
    assert_eq!(names(&body), vec!["board.drl"], "{body}");
    assert!(std::fs::read_to_string(mixed.join("board.drl"))
        .unwrap()
        .contains("INCH"));

    let gerber = dir.path().join("gerber-drill");
    let body = mcp.ok(
        "export_drill",
        json!({ "board": s(&board), "output_dir": s(&gerber), "format": "gerber" }),
    );
    let files = names(&body);
    assert!(
        !files.is_empty() && files.iter().all(|file| file.ends_with(".gbr")),
        "{files:?}"
    );

    let refused_dir = dir.path().join("refused");
    let refusal = mcp.refused(
        "export_drill",
        json!({ "board": s(&board), "output_dir": s(&refused_dir), "format": "gerber", "units": "in" }),
    );
    assert!(refusal.contains("units"), "{refusal}");
    assert!(
        !refused_dir.exists(),
        "a refused export created its output directory"
    );

    // A board without holes yields no Gerber drill file; that is reported as a
    // failure with the reason, not as a success with an empty file list.
    let holeless = dir.path().join("holeless.kicad_pcb");
    std::fs::copy(fixture("drc_ownership_j1.kicad_pcb"), &holeless).unwrap();
    let refusal = mcp.refused(
        "export_drill",
        json!({ "board": s(&holeless), "output_dir": s(&dir.path().join("holeless")), "format": "gerber" }),
    );
    assert!(refusal.contains("no drilled holes"), "{refusal}");
}

#[test]
#[ignore = "requires kicad-cli; run via e2e workflow"]
fn board_statistics_come_from_kicad() {
    let dir = tempfile::tempdir().unwrap();
    let board = board_copy(dir.path(), "drc_ownership_j1.kicad_pcb");
    let mut mcp = Mcp::spawn(&["pcb_export"]);

    let body = mcp.ok("get_board_statistics", json!({ "board": s(&board) }));
    let stats = &body["statistics"];
    assert_eq!(stats["board"]["has_outline"], true, "{body}");
    assert_eq!(stats["board"]["width"], "40.0000 mm", "{body}");
    assert!(stats["metadata"]["generator"]
        .as_str()
        .unwrap()
        .starts_with("KiCad"));
    assert_eq!(body["source"], "saved_file");

    let inches = mcp.ok(
        "get_board_statistics",
        json!({ "board": s(&board), "units": "in", "subtract_holes_from_board": true }),
    );
    assert!(inches["statistics"]["board"]["width"]
        .as_str()
        .unwrap()
        .ends_with("in"));

    let refusal = mcp.refused(
        "get_board_statistics",
        json!({ "board": s(&dir.path().join("missing.kicad_pcb")) }),
    );
    assert!(refusal.contains("board"), "{refusal}");
}

#[test]
#[ignore = "requires kicad-cli; run via e2e workflow"]
fn eagle_board_imports_and_never_replaces_an_existing_board() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("mini.brd");
    std::fs::write(&input, EAGLE_BOARD).unwrap();
    let output = dir.path().join("imported.kicad_pcb");
    let mut mcp = Mcp::spawn(&["pcb_export"]);

    let body = mcp.ok(
        "import_pcb",
        json!({ "input": s(&input), "output": s(&output), "format": "eagle" }),
    );
    assert_eq!(body["success"], true, "{body}");
    assert!(body["report"]["layer_mapping"].is_object(), "{body}");
    let board = std::fs::read_to_string(&output).unwrap();
    assert!(board.starts_with("(kicad_pcb"));
    assert_eq!(board.matches("(footprint ").count(), 2);
    assert_eq!(board.matches("(segment").count(), 1);
    assert_eq!(body["bytes"].as_u64().unwrap(), board.len() as u64);

    // Auto-detection reaches the same board.
    let auto = dir.path().join("auto.kicad_pcb");
    mcp.ok(
        "import_pcb",
        json!({ "input": s(&input), "output": s(&auto) }),
    );
    assert!(auto.is_file());

    // Non-destructive: the first import must survive a second attempt.
    let refusal = mcp.refused(
        "import_pcb",
        json!({ "input": s(&input), "output": s(&output) }),
    );
    assert!(refusal.contains("non-destructive"), "{refusal}");
    assert_eq!(std::fs::read_to_string(&output).unwrap(), board);

    let refusal = mcp.refused(
        "import_pcb",
        json!({ "input": s(&input), "output": s(&dir.path().join("wrong.txt")) }),
    );
    assert!(refusal.contains("kicad_pcb"), "{refusal}");

    // A file kicad-cli cannot read is an error and leaves nothing behind.
    let garbage = dir.path().join("garbage.brd");
    std::fs::write(&garbage, "this is not a board").unwrap();
    let failed = dir.path().join("failed.kicad_pcb");
    mcp.refused(
        "import_pcb",
        json!({ "input": s(&garbage), "output": s(&failed) }),
    );
    assert!(!failed.exists(), "a failed import left an output file");
}

#[test]
#[ignore = "requires kicad-cli; run via e2e workflow"]
fn jobset_runs_and_an_empty_run_is_not_success() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::copy(
        fixture("drc_ownership_j1.kicad_pcb"),
        dir.path().join("proj.kicad_pcb"),
    )
    .unwrap();
    let project = dir.path().join("proj.kicad_pro");
    std::fs::write(
        &project,
        r#"{"meta":{"filename":"proj.kicad_pro","version":3}}"#,
    )
    .unwrap();
    let jobset = dir.path().join("fab.kicad_jobset");
    std::fs::write(
        &jobset,
        json!({
            "jobs": [{
                "description": "stats",
                "id": "11111111-1111-4111-8111-111111111111",
                "settings": { "format": "json", "output_filename": "stats.json" },
                "type": "pcb_export_stats"
            }],
            "meta": { "version": 1 },
            "outputs": [{
                "description": "",
                "id": "22222222-2222-4222-8222-222222222222",
                "only": [],
                "settings": { "output_path": "jobout" },
                "type": "folder"
            }]
        })
        .to_string(),
    )
    .unwrap();
    let mut mcp = Mcp::spawn(&["pcb_export"]);

    let body = mcp.ok(
        "run_jobset",
        json!({ "project": s(&project), "jobset": s(&jobset), "stop_on_error": true }),
    );
    assert_eq!(body["success"], true, "{body}");
    assert_eq!(body["jobs_succeeded"], 1, "{body}");
    assert_eq!(body["jobs_failed"], 0, "{body}");
    let log = body["log"].as_str().unwrap();
    assert!(
        log.contains("Job successful") && !log.contains('\u{1b}'),
        "{log}"
    );
    assert!(dir.path().join("jobout/stats.json").is_file());

    // Selecting the one output by id runs the same job.
    let body = mcp.ok(
        "run_jobset",
        json!({
            "project": s(&project), "jobset": s(&jobset),
            "output_id": "22222222-2222-4222-8222-222222222222"
        }),
    );
    assert_eq!(body["jobs_succeeded"], 1, "{body}");

    // An unknown output id makes kicad-cli exit non-zero: an error, not a
    // success with nothing done.
    let refusal = mcp.refused(
        "run_jobset",
        json!({ "project": s(&project), "jobset": s(&jobset), "output_id": "no-such-output" }),
    );
    assert!(refusal.contains("kicad-cli exited"), "{refusal}");

    // A jobset that defines no output makes kicad-cli exit 0 having run
    // nothing. That must not be reported as a successful run.
    let empty = dir.path().join("no-outputs.kicad_jobset");
    std::fs::write(
        &empty,
        json!({
            "jobs": [{
                "description": "stats",
                "id": "11111111-1111-4111-8111-111111111111",
                "settings": { "format": "json", "output_filename": "stats.json" },
                "type": "pcb_export_stats"
            }],
            "meta": { "version": 1 },
            "outputs": []
        })
        .to_string(),
    )
    .unwrap();
    let refusal = mcp.refused(
        "run_jobset",
        json!({ "project": s(&project), "jobset": s(&empty) }),
    );
    assert!(refusal.contains("no job is known to have run"), "{refusal}");

    let refusal = mcp.refused(
        "run_jobset",
        json!({ "project": s(&project), "jobset": s(&dir.path().join("missing.kicad_jobset")) }),
    );
    assert!(refusal.contains("jobset"), "{refusal}");
}

#[test]
#[ignore = "requires kicad-cli; run via e2e workflow"]
fn library_symbols_and_footprints_plot_to_svg() {
    let dir = tempfile::tempdir().unwrap();
    let mut mcp = Mcp::spawn(&["library"]);

    // A symbol created through Konnect, then plotted by KiCad.
    let library = dir.path().join("probe.kicad_sym");
    mcp.ok(
        "create_symbol",
        json!({
            "library_path": s(&library), "name": "PROBE2", "reference_prefix": "U",
            "pins": [
                { "number": "1", "name": "IN", "type": "input", "x": -7.62, "y": 0, "angle": 0 },
                { "number": "2", "name": "OUT", "type": "output", "x": 7.62, "y": 0, "angle": 180 }
            ]
        }),
    );
    let symbol_out = dir.path().join("symbol-svg");
    let body = mcp.ok(
        "export_symbol_svg",
        json!({ "library_path": s(&library), "output_dir": s(&symbol_out), "symbol": "PROBE2" }),
    );
    assert!(body["count"].as_u64().unwrap() >= 1, "{body}");
    for file in names(&body) {
        let svg = std::fs::read_to_string(symbol_out.join(&file)).unwrap();
        assert!(svg.contains("<svg") && svg.contains("</svg>"), "{file}");
    }
    let refusal = mcp.refused(
        "export_symbol_svg",
        json!({ "library_path": s(&library), "output_dir": s(&symbol_out), "symbol": "NOT_THERE" }),
    );
    assert!(!refusal.is_empty());

    // A real KiCad footprint in a private .pretty library.
    let pretty = dir.path().join("probe.pretty");
    std::fs::create_dir(&pretty).unwrap();
    std::fs::copy(
        fixture("c_0603_1608metric_kicad10.kicad_mod"),
        pretty.join("C_0603_1608Metric.kicad_mod"),
    )
    .unwrap();
    let footprint_out = dir.path().join("footprint-svg");
    let body = mcp.ok(
        "export_footprint_svg",
        json!({
            "library_path": s(&pretty), "output_dir": s(&footprint_out),
            "footprint": "C_0603_1608Metric", "layers": ["F.Cu", "F.SilkS", "F.CrtYd"]
        }),
    );
    assert_eq!(body["count"], 1, "{body}");
    let svg = std::fs::read_to_string(footprint_out.join(&names(&body)[0])).unwrap();
    assert!(svg.contains("<svg"));

    let refusal = mcp.refused(
        "export_footprint_svg",
        json!({ "library_path": s(&dir.path().join("none.pretty")), "output_dir": s(&footprint_out) }),
    );
    assert!(refusal.contains("library_path"), "{refusal}");
}

#[test]
#[ignore = "requires kicad-cli; run via e2e workflow"]
fn gerber_position_and_plot_options_reach_kicad() {
    let dir = tempfile::tempdir().unwrap();
    let board = board_copy(dir.path(), "drc_ownership_j1.kicad_pcb");
    let mut mcp = Mcp::spawn(&["pcb_export", "verification"]);

    let copper = |directory: &Path| -> String {
        let file = std::fs::read_dir(directory)
            .unwrap()
            .flatten()
            .map(|entry| entry.path())
            .find(|path| path.to_string_lossy().contains("F_Cu"))
            .expect("no F.Cu gerber");
        std::fs::read_to_string(file).unwrap()
    };

    let plain = dir.path().join("gerber-default");
    mcp.ok(
        "export_gerber",
        json!({ "board": s(&board), "output_dir": s(&plain), "layers": ["F.Cu", "Edge.Cuts"], "drill_file": false }),
    );
    let default_copper = copper(&plain);
    assert!(
        default_copper.contains("%TF."),
        "X2 attributes expected by default"
    );
    assert!(default_copper.contains("%FSLAX46Y46*%"));

    let tuned = dir.path().join("gerber-tuned");
    mcp.ok(
        "export_gerber",
        json!({
            "board": s(&board), "output_dir": s(&tuned), "layers": ["F.Cu", "Edge.Cuts"],
            "drill_file": false, "disable_x2": true, "precision": 5, "check_zones": true,
            "subtract_soldermask": true, "variables": [{ "name": "REV", "value": "B" }]
        }),
    );
    let tuned_copper = copper(&tuned);
    assert!(!tuned_copper.contains("%TF."), "disable_x2 was not applied");
    assert!(
        tuned_copper.contains("%FSLAX45Y45*%"),
        "precision was not applied"
    );

    let refusal = mcp.refused(
        "export_gerber",
        json!({ "board": s(&board), "output_dir": s(&dir.path().join("never")), "precision": 4 }),
    );
    assert!(refusal.contains("precision"), "{refusal}");
    assert!(!dir.path().join("never").exists());

    // Position file filters.
    let all = dir.path().join("all.csv");
    let smd = dir.path().join("th-excluded.csv");
    mcp.ok(
        "export_position_file",
        json!({ "board": s(&board), "output": s(&all) }),
    );
    let body = mcp.ok(
        "export_position_file",
        json!({
            "board": s(&board), "output": s(&smd), "exclude_dnp": true, "smd_only": true,
            "exclude_through_hole": true, "bottom_negate_x": true, "use_drill_file_origin": true
        }),
    );
    assert_eq!(body["exclude_dnp"], true, "{body}");
    assert!(std::fs::read_to_string(&smd).unwrap().starts_with("Ref,"));
    let refusal = mcp.refused(
        "export_position_file",
        json!({
            "board": s(&board), "output": s(&dir.path().join("p.gbr")),
            "format": "gerber", "side": "front", "smd_only": true
        }),
    );
    assert!(refusal.contains("smd_only"), "{refusal}");

    // 2-D plots.
    let svg = dir.path().join("fit.svg");
    mcp.ok(
        "export_svg",
        json!({
            "board": s(&board), "output": s(&svg), "layers": ["F.Cu", "Edge.Cuts"],
            "mirror": true, "fit_page_to_board": true, "exclude_drawing_sheet": true
        }),
    );
    assert!(std::fs::read_to_string(&svg).unwrap().contains("<svg"));
    let pdf = dir.path().join("plot.pdf");
    mcp.ok(
        "export_pdf",
        json!({
            "board": s(&board), "output": s(&pdf), "layers": ["F.Cu", "Edge.Cuts"],
            "negative": true, "include_border_title": true, "variables": [{ "name": "REV", "value": "C" }]
        }),
    );
    assert!(std::fs::read(&pdf).unwrap().starts_with(b"%PDF"));

    // DRC with every per-track error reported.
    let drc = mcp.ok(
        "run_drc",
        json!({ "board": s(&board), "all_track_errors": true }),
    );
    assert!(drc.is_object(), "{drc}");
    let refusal = mcp.refused(
        "run_drc",
        json!({ "board": s(&board), "all_track_errors": "yes" }),
    );
    assert!(refusal.contains("all_track_errors"), "{refusal}");
}

#[test]
#[ignore = "requires kicad-cli; run via e2e workflow"]
fn schematic_bom_netlist_and_plot_options_reach_kicad() {
    let dir = tempfile::tempdir().unwrap();
    let schematic = dir.path().join("design.kicad_sch");
    std::fs::copy(fixture("component_fields_kicad10.kicad_sch"), &schematic).unwrap();
    let mut mcp = Mcp::spawn(&["pcb_export", "sch_export"]);

    let bom = dir.path().join("bom.csv");
    mcp.ok(
        "export_bom",
        json!({
            "schematic": s(&schematic), "output": s(&bom), "exclude_dnp": false,
            "fields": "Reference,Value", "field_delimiter": ";", "string_delimiter": "'",
            "sort_field": "Value"
        }),
    );
    let header = std::fs::read_to_string(&bom).unwrap();
    assert!(
        header.lines().next().unwrap().contains("';'"),
        "delimiters were not applied: {header}"
    );

    for (format, needle) in [
        ("kicad", "(export"),
        ("kicadxml", "<?xml"),
        ("spice", ".end"),
        ("spicemodel", ".subckt"),
        ("orcadpcb2", "( {"),
        ("cadstar", ".HEA"),
        ("pads", "*PADS-PCB*"),
        ("allegro", "$PACKAGES"),
    ] {
        let output = dir.path().join(format!("netlist.{format}"));
        let body = mcp.ok(
            "generate_netlist",
            json!({ "schematic": s(&schematic), "output": s(&output), "format": format }),
        );
        let text = std::fs::read_to_string(&output).unwrap();
        assert!(
            text.contains(needle),
            "{format} netlist lacks {needle:?}: {}",
            &text[..text.len().min(200)]
        );
        assert_eq!(body["bytes"].as_u64().unwrap(), text.len() as u64);
    }

    let svg = dir.path().join("sheet.svg");
    mcp.ok(
        "export_schematic_svg",
        json!({
            "schematic": s(&schematic), "output": s(&svg),
            "exclude_drawing_sheet": true, "no_background_color": true, "draw_hop_over": true
        }),
    );
    assert!(dir.path().join("design.svg").is_file());
    let pdf = dir.path().join("sheet.pdf");
    mcp.ok(
        "export_schematic_pdf",
        json!({
            "schematic": s(&schematic), "output": s(&pdf),
            "exclude_drawing_sheet": true, "variables": [{ "name": "REV", "value": "D" }]
        }),
    );
    assert!(std::fs::read(&pdf).unwrap().starts_with(b"%PDF"));

    let refusal = mcp.refused(
        "export_schematic_pdf",
        json!({ "schematic": s(&schematic), "output": s(&pdf), "variables": [{ "name": "A=B", "value": "x" }] }),
    );
    assert!(refusal.contains("variables"), "{refusal}");
}

/// Batch 2 — schematic title block, component flags and mirroring — judged by
/// KiCad itself: what kicad-cli renders, lists in a BOM and nets together
/// after Konnect edited the file.
#[test]
#[ignore = "requires kicad-cli; run via e2e workflow"]
fn schematic_title_block_flags_and_mirror_are_accepted_by_kicad() {
    let dir = tempfile::tempdir().unwrap();
    let schematic = dir.path().join("design.kicad_sch");
    std::fs::copy(fixture("component_fields_kicad10.kicad_sch"), &schematic).unwrap();
    let mut mcp = Mcp::spawn(&[
        "pcb_export",
        "sch_export",
        "sch_hierarchy",
        "sch_components",
    ]);

    // ── Title block: KiCad draws what Konnect wrote ──
    let before = mcp.ok(
        "get_schematic_title_block",
        json!({ "schematic": s(&schematic) }),
    );
    assert_eq!(before["title"], "", "{before}");
    let set = mcp.ok(
        "set_schematic_title_block",
        json!({
            "schematic": s(&schematic),
            "title": "Konnect E2E Title", "revision": "R7", "company": "Probe \"Works\"",
            "date": "2026-11-26", "comments": { "1": "first comment", "4": "fourth comment" }
        }),
    );
    assert_eq!(set["present"], true, "{set}");
    assert_eq!(set["comments"]["4"], "fourth comment", "{set}");
    let svg_path = dir.path().join("titled.svg");
    mcp.ok(
        "export_schematic_svg",
        json!({ "schematic": s(&schematic), "output": s(&svg_path) }),
    );
    let svg = std::fs::read_to_string(dir.path().join("design.svg")).unwrap();
    for needle in [
        "Konnect E2E Title",
        "R7",
        "2026-11-26",
        "first comment",
        "fourth comment",
    ] {
        assert!(svg.contains(needle), "KiCad did not render {needle:?}");
    }
    assert!(svg.contains("Probe") && svg.contains("Works"));

    // Clearing an entry removes it from KiCad's render; the rest stay.
    let cleared = mcp.ok(
        "set_schematic_title_block",
        json!({ "schematic": s(&schematic), "revision": "", "comments": { "4": "" } }),
    );
    assert_eq!(cleared["revision"], "", "{cleared}");
    assert_eq!(cleared["changed_fields"], json!(["revision", "comments.4"]));
    mcp.ok(
        "export_schematic_svg",
        json!({ "schematic": s(&schematic), "output": s(&svg_path) }),
    );
    let svg = std::fs::read_to_string(dir.path().join("design.svg")).unwrap();
    assert!(svg.contains("Konnect E2E Title") && svg.contains("first comment"));
    assert!(!svg.contains("fourth comment"));
    let refusal = mcp.refused(
        "set_schematic_title_block",
        json!({ "schematic": s(&schematic), "comments": { "12": "x" } }),
    );
    assert!(refusal.contains("comments"), "{refusal}");

    // ── Flags: KiCad's BOM obeys DNP and exclude-from-BOM ──
    let bom_refs = |mcp: &mut Mcp, name: &str, exclude_dnp: bool| -> String {
        let bom = dir.path().join(name);
        mcp.ok(
            "export_bom",
            json!({
                "schematic": s(&schematic), "output": s(&bom),
                "fields": "Reference,Value,${DNP}", "exclude_dnp": exclude_dnp
            }),
        );
        std::fs::read_to_string(bom).unwrap()
    };
    let baseline = bom_refs(&mut mcp, "bom0.csv", true);
    assert!(baseline.contains("\"R1\""), "{baseline}");

    let flagged = mcp.ok(
        "set_schematic_component_attributes",
        json!({ "schematic": s(&schematic), "references": ["R1"], "dnp": true }),
    );
    assert_eq!(flagged["changed_units"], 1, "{flagged}");
    let without_dnp = bom_refs(&mut mcp, "bom1.csv", true);
    assert!(
        !without_dnp.contains("\"R1\""),
        "DNP part still in BOM: {without_dnp}"
    );
    let with_dnp = bom_refs(&mut mcp, "bom2.csv", false);
    let r1_row = with_dnp
        .lines()
        .find(|line| line.contains("\"R1\""))
        .expect("R1 row");
    assert!(
        r1_row.contains("DNP"),
        "KiCad does not see R1 as DNP: {r1_row}"
    );

    mcp.ok(
        "set_schematic_component_attributes",
        json!({ "schematic": s(&schematic), "references": ["R1"], "dnp": false, "in_bom": false }),
    );
    let excluded = bom_refs(&mut mcp, "bom3.csv", false);
    assert!(
        !excluded.contains("\"R1\""),
        "excluded-from-BOM part listed: {excluded}"
    );
    mcp.ok(
        "set_schematic_component_attributes",
        json!({ "schematic": s(&schematic), "references": ["R1"], "in_bom": true }),
    );
    assert!(bom_refs(&mut mcp, "bom4.csv", true).contains("\"R1\""));

    // ── Mirror: pins move as a reflection, and KiCad still nets the sheet ──
    let pins = |mcp: &mut Mcp| -> Vec<(String, f64, f64)> {
        let body = mcp.ok(
            "get_schematic_pin_locations",
            json!({ "schematic": s(&schematic), "reference": "R1" }),
        );
        let mut pins: Vec<(String, f64, f64)> = Vec::new();
        fn collect(value: &Value, out: &mut Vec<(String, f64, f64)>) {
            match value {
                Value::Object(map) => {
                    let number = map
                        .get("pin_number")
                        .or_else(|| map.get("number"))
                        .and_then(Value::as_str);
                    if let (Some(number), Some(x), Some(y)) = (
                        number,
                        map.get("x").and_then(Value::as_f64),
                        map.get("y").and_then(Value::as_f64),
                    ) {
                        out.push((number.to_string(), x, y));
                    }
                    for child in map.values() {
                        collect(child, out);
                    }
                }
                Value::Array(items) => items.iter().for_each(|item| collect(item, out)),
                _ => {}
            }
        }
        collect(&body, &mut pins);
        pins.sort_by(|a, b| a.0.cmp(&b.0));
        // The response may state a pin in more than one place.
        pins.dedup_by(|a, b| a.0 == b.0);
        pins
    };
    let placed = mcp.ok(
        "get_schematic_component",
        json!({ "schematic": s(&schematic), "reference": "R1" }),
    );
    let origin_y = placed["y"].as_f64().unwrap();
    let before_pins = pins(&mut mcp);
    assert_eq!(before_pins.len(), 2, "{before_pins:?}");
    let mirrored = mcp.ok(
        "mirror_schematic_component",
        json!({ "schematic": s(&schematic), "reference": "R1", "mirror": "x" }),
    );
    assert_eq!(mirrored["mirror_x"], true, "{mirrored}");
    let after_pins = pins(&mut mcp);
    for (before, after) in before_pins.iter().zip(&after_pins) {
        assert_eq!(before.0, after.0);
        assert!((before.1 - after.1).abs() < 1e-6, "x must not change");
        assert!(
            ((2.0 * origin_y - before.2) - after.2).abs() < 1e-6,
            "pin {} was not reflected about the symbol origin: {before:?} -> {after:?}",
            before.0
        );
    }
    // KiCad parses the edited sheet and still exports its netlist and plot.
    let netlist = dir.path().join("after.net");
    mcp.ok(
        "generate_netlist",
        json!({ "schematic": s(&schematic), "output": s(&netlist) }),
    );
    assert!(std::fs::read_to_string(&netlist)
        .unwrap()
        .contains("(ref \"R1\")"));
    let erc = mcp.call("run_erc", json!({ "schematic": s(&schematic) }));
    assert_ne!(
        erc["isError"],
        json!(true),
        "KiCad ERC could not load the sheet: {erc}"
    );
}

/// Regressions for defects found in review: each case here failed, or
/// misreported, before its fix.
#[test]
#[ignore = "requires kicad-cli; run via e2e workflow"]
fn review_regressions_hold_against_real_kicad() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::copy(
        fixture("drc_ownership_j1.kicad_pcb"),
        dir.path().join("proj.kicad_pcb"),
    )
    .unwrap();
    std::fs::write(
        dir.path().join("proj.kicad_pro"),
        r#"{"meta":{"filename":"proj.kicad_pro","version":3}}"#,
    )
    .unwrap();
    std::fs::write(
        dir.path().join("fab.kicad_jobset"),
        json!({
            "jobs": [{
                "description": "stats",
                "id": "11111111-1111-4111-8111-111111111111",
                "settings": { "format": "json", "output_filename": "stats.json" },
                "type": "pcb_export_stats"
            }],
            "meta": { "version": 1 },
            "outputs": [{
                "description": "", "id": "22222222-2222-4222-8222-222222222222",
                "only": [], "settings": { "output_path": "jobout" }, "type": "folder"
            }]
        })
        .to_string(),
    )
    .unwrap();
    let schematic = dir.path().join("design.kicad_sch");
    std::fs::copy(fixture("component_fields_kicad10.kicad_sch"), &schematic).unwrap();

    // The server runs inside the project directory and is given RELATIVE
    // paths: kicad-cli also runs there, and must not resolve them twice.
    let mut mcp = Mcp::spawn_in(Some(dir.path()), &["pcb_export", "sch_export"]);
    let body = mcp.ok(
        "run_jobset",
        json!({ "project": "proj.kicad_pro", "jobset": "fab.kicad_jobset" }),
    );
    assert_eq!(body["jobs_succeeded"], 1, "{body}");
    assert!(dir.path().join("jobout/stats.json").is_file());

    // A netlist that already exists is replaced by this run's output, and a
    // refused option creates no output directory.
    let netlist = dir.path().join("design.net");
    std::fs::write(&netlist, "stale netlist from an earlier run").unwrap();
    let body = mcp.ok(
        "generate_netlist",
        json!({ "schematic": s(&schematic), "output": s(&netlist) }),
    );
    let text = std::fs::read_to_string(&netlist).unwrap();
    assert!(
        text.starts_with("(export"),
        "stale netlist was reported as exported"
    );
    assert_eq!(body["bytes"].as_u64().unwrap(), text.len() as u64);
    let never = dir.path().join("never/made.net");
    let refusal = mcp.refused(
        "generate_netlist",
        json!({ "schematic": s(&schematic), "output": s(&never), "variant": "-x" }),
    );
    assert!(refusal.contains("variant"), "{refusal}");
    assert!(
        !never.parent().unwrap().exists(),
        "a refused export left a directory"
    );

    // Delimiters that look like options or are empty are legitimate.
    let bom = dir.path().join("bom.csv");
    mcp.ok(
        "export_bom",
        json!({
            "schematic": s(&schematic), "output": s(&bom), "exclude_dnp": false,
            "fields": "Reference,Value", "string_delimiter": "", "ref_delimiter": "-",
            "field_delimiter": "|"
        }),
    );
    let csv = std::fs::read_to_string(&bom).unwrap();
    assert_eq!(csv.lines().next().unwrap(), "Reference|Value", "{csv}");

    // A failed export does not leave its output directory behind.
    let drill_dir = dir.path().join("no-holes-drill");
    mcp.refused(
        "export_drill",
        json!({ "board": "proj.kicad_pcb", "output_dir": s(&drill_dir), "format": "gerber" }),
    );
    assert!(
        !drill_dir.exists(),
        "a failed drill export left its directory"
    );

    // Malformed arguments are refused, never read as the default.
    let refusal = mcp.refused(
        "import_pcb",
        json!({ "input": "proj.kicad_pcb", "output": s(&dir.path().join("x.kicad_pcb")), "format": 5 }),
    );
    assert!(refusal.contains("format"), "{refusal}");
    let refusal = mcp.refused(
        "export_3d",
        json!({
            "board": "proj.kicad_pcb", "output": s(&dir.path().join("x.step")),
            "origin": "grid", "user_origin": "1x1mm"
        }),
    );
    assert!(refusal.contains("user_origin"), "{refusal}");
    let refusal = mcp.refused(
        "export_pdf",
        json!({
            "board": "proj.kicad_pcb", "output": s(&dir.path().join("x.pdf")),
            "drawing_sheet": "does-not-exist.kicad_wks"
        }),
    );
    assert!(refusal.contains("drawing_sheet"), "{refusal}");
}

fn sexp_fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../konnect-sexp/tests/fixtures")
        .join(name)
}

/// Custom DRC rules and severities, judged by KiCad's own DRC.
#[test]
#[ignore = "requires kicad-cli; run via e2e workflow"]
fn custom_drc_rules_are_verified_by_kicad_and_change_its_report() {
    let dir = tempfile::tempdir().unwrap();
    let board = dir.path().join("r.kicad_pcb");
    std::fs::copy(sexp_fixture("pic_programmer.kicad_pcb"), &board).unwrap();
    std::fs::write(
        dir.path().join("r.kicad_pro"),
        r#"{"meta":{"filename":"r.kicad_pro","version":3}}"#,
    )
    .unwrap();
    let mut mcp = Mcp::spawn(&["verification", "pcb_routing"]);
    let rules_of = |body: &Value| -> Vec<String> {
        body["violations"]
            .as_array()
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| item["rule"].as_str().map(String::from))
                    .collect()
            })
            .unwrap_or_default()
    };
    let drc = |mcp: &mut Mcp| mcp.ok("run_drc", json!({ "board": s(&board), "limit": 5000 }));

    let baseline = drc(&mut mcp);
    let baseline_count = baseline["total_violations"].as_u64().unwrap();

    // A rule KiCad accepts is written, reported accepted, and enforced.
    let set = mcp.ok(
        "set_custom_drc_rule",
        json!({
            "board": s(&board), "name": "qa wide clearance", "layer": "outer",
            "condition": "A.Type == 'track' && B.Type == 'track'",
            "constraints": [{ "type": "clearance", "min": 2.5 }]
        }),
    );
    assert_eq!(set["kicad_accepts_rule"], true, "{set}");
    assert_eq!(set["kicad_accepts_file"], true, "{set}");
    let with_rule = drc(&mut mcp);
    assert!(
        with_rule["total_violations"].as_u64().unwrap() > baseline_count + 50,
        "the rule was not enforced: {} vs {baseline_count}",
        with_rule["total_violations"]
    );
    assert!(with_rule.to_string().contains("qa wide clearance"));

    // A rule KiCad would reject is refused and the file is left as it was.
    let rules_file = dir.path().join("r.kicad_dru");
    let before = std::fs::read_to_string(&rules_file).unwrap();
    for condition in [
        "A.Bogus == 3",
        "A.NetClass ==== 3 ((",
        "A.notAFunction('x')",
    ] {
        let refusal = mcp.refused(
            "set_custom_drc_rule",
            json!({
                "board": s(&board), "name": "bad", "condition": condition,
                "constraints": [{ "type": "clearance", "min": 1 }]
            }),
        );
        assert!(refusal.contains("KiCad does not accept"), "{refusal}");
    }
    assert_eq!(std::fs::read_to_string(&rules_file).unwrap(), before);

    // A hand-written broken rule silently disables every rule in KiCad;
    // listing exposes it and names it.
    std::fs::write(
        &rules_file,
        format!("{before}\n(rule \"hand broken\"\n  (condition \"A.Nope == 1\")\n  (constraint clearance (min 1mm)))\n"),
    )
    .unwrap();
    let silently_off = drc(&mut mcp);
    assert_eq!(
        silently_off["total_violations"].as_u64().unwrap(),
        baseline_count,
        "KiCad no longer drops the whole file for one bad rule; revisit the verification"
    );
    let listed = mcp.ok("list_custom_drc_rules", json!({ "board": s(&board) }));
    assert_eq!(listed["kicad_accepts_file"], false, "{listed}");
    assert_eq!(listed["rejected_rules"], json!(["hand broken"]), "{listed}");
    mcp.ok(
        "delete_custom_drc_rule",
        json!({ "board": s(&board), "name": "hand broken" }),
    );
    let listed = mcp.ok("list_custom_drc_rules", json!({ "board": s(&board) }));
    assert_eq!(listed["kicad_accepts_file"], true, "{listed}");
    assert_eq!(listed["count"], 1);
    mcp.ok(
        "delete_custom_drc_rule",
        json!({ "board": s(&board), "name": "qa wide clearance" }),
    );
    mcp.refused(
        "delete_custom_drc_rule",
        json!({ "board": s(&board), "name": "qa wide clearance" }),
    );

    // Ignoring a check removes its violations from KiCad's report.
    let plain = drc(&mut mcp);
    let rules = rules_of(&plain);
    let target = rules.first().expect("the fixture has violations").clone();
    let hits = rules.iter().filter(|rule| **rule == target).count() as u64;
    let changed = mcp.ok(
        "set_rule_severity",
        json!({ "board": s(&board), "check": "drc", "rule": target, "severity": "ignore" }),
    );
    assert_eq!(changed["severity"], "ignore", "{changed}");
    let ignored = drc(&mut mcp);
    assert_eq!(
        ignored["total_violations"].as_u64().unwrap(),
        plain["total_violations"].as_u64().unwrap() - hits
    );
    assert!(!rules_of(&ignored).contains(&target));
    let refusal = mcp.refused(
        "set_rule_severity",
        json!({ "board": s(&board), "check": "drc", "rule": "no_such_check", "severity": "ignore" }),
    );
    assert!(refusal.contains("not a KiCad DRC check"), "{refusal}");

    // Differential-pair settings reach the project file KiCad reads.
    mcp.ok(
        "create_netclass",
        json!({ "board": s(&board), "name": "USB", "diff_pair_width": 0.2, "diff_pair_gap": 0.15 }),
    );
    let project: Value =
        serde_json::from_str(&std::fs::read_to_string(dir.path().join("r.kicad_pro")).unwrap())
            .unwrap();
    let usb = project["net_settings"]["classes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|class| class["name"] == "USB")
        .unwrap();
    assert_eq!(usb["diff_pair_gap"], 0.15);
    assert_eq!(usb["diff_pair_width"], 0.2);
    assert!(
        usb.get("microvia_drill").is_none(),
        "unnamed settings must stay unset"
    );
    drc(&mut mcp);
}

/// Schematic drawing items, text variables and the format upgrade: KiCad must
/// keep them through its own re-save, draw them, and net them.
#[test]
#[ignore = "requires kicad-cli; run via e2e workflow"]
fn schematic_drawing_items_survive_kicads_resave_and_reach_its_netlist() {
    let dir = tempfile::tempdir().unwrap();
    let schematic = dir.path().join("d.kicad_sch");
    std::fs::copy(fixture("power_rail.kicad_sch"), &schematic).unwrap();
    std::fs::write(
        dir.path().join("d.kicad_pro"),
        r#"{"meta":{"filename":"d.kicad_pro","version":3}}"#,
    )
    .unwrap();
    let board = dir.path().join("d.kicad_pcb");
    let mut mcp = Mcp::spawn(&[
        "sch_drawing",
        "sch_analysis",
        "sch_export",
        "sch_hierarchy",
        "sch_batch",
        "pcb_board",
        "pcb_export",
        "pcb_routing",
    ]);

    let wires = mcp.ok(
        "list_schematic_wires",
        json!({ "schematic": s(&schematic) }),
    );
    let wire = &wires["wires"][0];
    let (mid_x, mid_y) = (
        (wire["x1"].as_f64().unwrap() + wire["x2"].as_f64().unwrap()) / 2.0,
        (wire["y1"].as_f64().unwrap() + wire["y2"].as_f64().unwrap()) / 2.0,
    );

    let graphics = mcp.ok(
        "add_schematic_graphic",
        json!({
            "schematic": s(&schematic), "stroke_width": 0.25, "stroke_style": "dash",
            "fill": "background",
            "shapes": [
                { "type": "rectangle", "x1": 20, "y1": 20, "x2": 60, "y2": 40 },
                { "type": "circle", "cx": 80, "cy": 30, "radius": 5 },
                { "type": "arc", "x1": 100, "y1": 30, "mid_x": 105, "mid_y": 25, "x2": 110, "y2": 30 },
                { "type": "polyline", "points": [{ "x": 20, "y": 50 }, { "x": 40, "y": 50 }, { "x": 40, "y": 60 }] }
            ]
        }),
    );
    assert_eq!(graphics["count"], 4);
    let before_bad = std::fs::read_to_string(&schematic).unwrap();
    mcp.refused(
        "add_schematic_graphic",
        json!({
            "schematic": s(&schematic),
            "shapes": [
                { "type": "circle", "cx": 1, "cy": 1, "radius": 2 },
                { "type": "rectangle", "x1": 0, "y1": 0, "x2": 0, "y2": 1 }
            ]
        }),
    );
    assert_eq!(
        std::fs::read_to_string(&schematic).unwrap(),
        before_bad,
        "one bad shape must refuse the whole call"
    );
    let text_box = mcp.ok(
        "add_schematic_text_box",
        json!({
            "schematic": s(&schematic), "text": "QA NOTE \"quoted\"\nsecond line",
            "x": 120, "y": 20, "width": 50, "height": 15, "border": false
        }),
    );
    let directive = mcp.ok(
        "add_directive_label",
        json!({ "schematic": s(&schematic), "netclass": "HV", "x": mid_x, "y": mid_y }),
    );
    let refusal = mcp.refused(
        "add_directive_label",
        json!({ "schematic": s(&schematic), "netclass": "HV", "x": mid_x + 0.33, "y": mid_y + 0.77 }),
    );
    assert!(refusal.contains("not on a wire"), "{refusal}");
    mcp.ok(
        "create_netclass",
        json!({ "board": s(&board), "name": "HV", "clearance": 1.5 }),
    );

    // KiCad re-saves the sheet; every item must still be there.
    let upgraded = mcp.ok(
        "upgrade_file_format",
        json!({ "path": s(&schematic), "force": true }),
    );
    assert_eq!(upgraded["kind"], "schematic", "{upgraded}");
    let saved = std::fs::read_to_string(&schematic).unwrap();
    let mut ids: Vec<String> = graphics["graphics"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["uuid"].as_str().unwrap().to_string())
        .collect();
    ids.push(text_box["uuid"].as_str().unwrap().to_string());
    ids.push(directive["uuid"].as_str().unwrap().to_string());
    for id in &ids {
        assert!(saved.contains(id), "KiCad dropped item {id} on re-save");
    }

    // KiCad puts the wire's net in the directive's class.
    let netlist = dir.path().join("d.net");
    mcp.ok(
        "generate_netlist",
        json!({ "schematic": s(&schematic), "output": s(&netlist) }),
    );
    assert!(
        std::fs::read_to_string(&netlist)
            .unwrap()
            .contains("(class \"HV,"),
        "the directive did not put its net in class HV"
    );

    // Renaming a net renames it in KiCad's netlist.
    let labels = mcp.ok(
        "list_schematic_labels",
        json!({ "schematic": s(&schematic) }),
    );
    let old = labels["labels"][0]["net"].as_str().unwrap().to_string();
    let renamed = mcp.ok(
        "rename_schematic_net",
        json!({ "schematic": s(&schematic), "net": old, "new_name": "RENAMED_NET" }),
    );
    assert_eq!(renamed["renamed"], 1, "{renamed}");
    mcp.ok(
        "generate_netlist",
        json!({ "schematic": s(&schematic), "output": s(&netlist) }),
    );
    assert!(std::fs::read_to_string(&netlist)
        .unwrap()
        .contains("RENAMED_NET"));
    mcp.refused(
        "rename_schematic_net",
        json!({ "schematic": s(&schematic), "net": "NOT_A_NET", "new_name": "X" }),
    );

    // Text variables written to the project file are expanded by KiCad.
    let set = mcp.ok(
        "set_text_variables",
        json!({ "board": s(&board), "variables": [{ "name": "REV", "value": "C7" }] }),
    );
    assert_eq!(set["source"], "project_file", "{set}");
    mcp.ok(
        "set_schematic_title_block",
        json!({ "schematic": s(&schematic), "title": "Board rev ${REV}" }),
    );
    mcp.ok(
        "export_schematic_svg",
        json!({ "schematic": s(&schematic), "output": s(&dir.path().join("o.svg")) }),
    );
    let svg = std::fs::read_to_string(dir.path().join("d.svg")).unwrap();
    assert!(
        svg.contains("Board rev C7"),
        "KiCad did not expand the text variable"
    );
    assert!(svg.contains("QA NOTE"), "KiCad did not draw the text box");
    let read = mcp.ok("get_text_variables", json!({ "board": s(&board) }));
    assert_eq!(read["variables"]["REV"], "C7");

    // Bus aliases live in the project file.
    let alias = mcp.ok(
        "set_bus_alias",
        json!({ "schematic": s(&schematic), "name": "USB", "members": ["DP", "DM"] }),
    );
    assert_eq!(alias["members"], json!(["DP", "DM"]));
    let removed = mcp.ok(
        "set_bus_alias",
        json!({ "schematic": s(&schematic), "name": "USB", "members": [] }),
    );
    assert_eq!(removed["removed"], true);

    // Drawing items are removed by UUID like any other item.
    mcp.ok(
        "batch_delete",
        json!({ "schematic": s(&schematic), "uuids": [ids[0], ids[4]] }),
    );
    let saved = std::fs::read_to_string(&schematic).unwrap();
    assert!(!saved.contains(&ids[0]) && !saved.contains(&ids[4]));
    let erc = mcp.call("run_erc", json!({ "schematic": s(&schematic) }));
    assert_ne!(
        erc["isError"],
        json!(true),
        "KiCad could not load the sheet: {erc}"
    );
}

/// Library edits, judged by KiCad's own library re-save.
#[test]
#[ignore = "requires kicad-cli; run via e2e workflow"]
fn library_edits_survive_kicads_library_resave() {
    let dir = tempfile::tempdir().unwrap();
    let pretty = dir.path().join("qa.pretty");
    std::fs::create_dir(&pretty).unwrap();
    let footprint = pretty.join("C_0603.kicad_mod");
    std::fs::copy(fixture("c_0603_1608metric_kicad10.kicad_mod"), &footprint).unwrap();
    let mut mcp = Mcp::spawn(&["library_edit", "library", "pcb_export"]);

    mcp.ok(
        "add_footprint_pad",
        json!({
            "footprint_path": s(&footprint), "number": "TP1", "type": "smd",
            "shape": "roundrect", "x": 0, "y": 2, "width": 1, "height": 1,
            "property": "testpoint", "solder_mask_margin": 0.05,
            "solder_paste_margin": -0.02, "roundrect_rratio": 0.2
        }),
    );
    mcp.ok(
        "add_footprint_pad",
        json!({
            "footprint_path": s(&footprint), "number": "3", "type": "thru_hole",
            "shape": "circle", "x": 0, "y": -2, "width": 1.6, "height": 1.6, "drill": 0.8
        }),
    );
    for (args, field) in [
        (
            json!({ "number": "1", "type": "smd", "shape": "rect", "x": 3, "y": 0, "width": 1, "height": 1 }),
            "number",
        ),
        (
            json!({ "number": "9", "type": "thru_hole", "shape": "circle", "x": 3, "y": 0, "width": 1, "height": 1 }),
            "drill",
        ),
        (
            json!({ "number": "9", "type": "smd", "shape": "circle", "x": 3, "y": 0, "width": 1, "height": 2 }),
            "height",
        ),
    ] {
        let mut full = args;
        full["footprint_path"] = json!(s(&footprint));
        let refusal = mcp.refused("add_footprint_pad", full);
        assert!(refusal.contains(field), "{refusal}");
    }
    mcp.ok(
        "upgrade_file_format",
        json!({ "path": s(&pretty), "force": true }),
    );
    let saved = std::fs::read_to_string(&footprint).unwrap();
    for needle in [
        "(pad \"TP1\"",
        "pad_prop_testpoint",
        "solder_mask_margin 0.05",
        "solder_paste_margin -0.02",
        "(pad \"3\" thru_hole",
    ] {
        assert!(saved.contains(needle), "KiCad's re-save lost {needle}");
    }
    mcp.ok(
        "delete_footprint_pad",
        json!({ "footprint_path": s(&footprint), "pad_number": "3" }),
    );
    mcp.refused(
        "delete_footprint_pad",
        json!({ "footprint_path": s(&footprint), "pad_number": "77" }),
    );
    assert!(!std::fs::read_to_string(&footprint)
        .unwrap()
        .contains("(pad \"3\""));

    // Symbols: a library made here, extended by copies and edits.
    let library = dir.path().join("qa.kicad_sym");
    let second = dir.path().join("second.kicad_sym");
    for (path, name) in [(&library, "SEED"), (&second, "OTHER")] {
        mcp.ok(
            "create_symbol",
            json!({
                "library_path": s(path), "name": name, "reference_prefix": "U",
                "pins": [{ "number": "1", "name": "A", "type": "input", "x": -5.08, "y": 0, "angle": 0 }]
            }),
        );
    }
    let copied = mcp.ok(
        "copy_symbol",
        json!({
            "source_library": s(&library), "symbol_name": "SEED",
            "target_library": s(&second), "new_name": "SEED_COPY"
        }),
    );
    assert_eq!(copied["symbol_count"], 2, "{copied}");
    let refusal = mcp.refused(
        "copy_symbol",
        json!({
            "source_library": s(&library), "symbol_name": "SEED",
            "target_library": s(&second), "new_name": "SEED_COPY"
        }),
    );
    assert!(refusal.contains("already defines"), "{refusal}");
    let edited = mcp.ok(
        "edit_symbol_properties",
        json!({
            "library_path": s(&second), "symbol_name": "SEED_COPY",
            "value": "SEED_COPY", "footprint": "Resistor_SMD:R_0603_1608Metric",
            "description": "QA \"part\"", "keywords": "qa seed", "footprint_filters": "R_*"
        }),
    );
    assert_eq!(
        edited["properties"]["Footprint"],
        "Resistor_SMD:R_0603_1608Metric"
    );
    mcp.ok(
        "upgrade_file_format",
        json!({ "path": s(&second), "force": true }),
    );
    let saved = std::fs::read_to_string(&second).unwrap();
    for needle in [
        "(symbol \"SEED_COPY\"",
        "\"SEED_COPY_0_1\"",
        "Resistor_SMD:R_0603_1608Metric",
        "qa seed",
        "R_*",
    ] {
        assert!(saved.contains(needle), "KiCad's re-save lost {needle}");
    }
    assert!(!saved.contains("\"SEED_0_1\""), "a unit kept the old name");
    let plotted = mcp.ok(
        "export_symbol_svg",
        json!({ "library_path": s(&second), "output_dir": s(&dir.path().join("svg")), "symbol": "SEED_COPY" }),
    );
    assert!(plotted["count"].as_u64().unwrap() >= 1);

    mcp.refused("delete_footprint", json!({ "footprint_path": s(&second) }));
    assert!(second.is_file(), "a refused delete removed a file");
    mcp.ok(
        "delete_footprint",
        json!({ "footprint_path": s(&footprint) }),
    );
    assert!(!footprint.exists());
}

/// The vertex count and bounding-box size (mm) of every filled `<path>` in an
/// SVG KiCad plotted: one per pad on a copper-only footprint plot.
fn svg_paths(svg: &str) -> Vec<(usize, f64, f64)> {
    let mut out = Vec::new();
    for chunk in svg.split("<path").skip(1) {
        let Some(d) = chunk.split("d=\"").nth(1).and_then(|d| d.split('"').next()) else {
            continue;
        };
        let points: Vec<(f64, f64)> = d
            .split(|c: char| c.is_whitespace() || c == 'M' || c == 'L' || c == 'Z')
            .filter_map(|pair| {
                let (x, y) = pair.split_once(',')?;
                Some((x.parse().ok()?, y.parse().ok()?))
            })
            .collect();
        if points.is_empty() {
            continue;
        }
        let (min_x, max_x, min_y, max_y) = points.iter().fold(
            (f64::MAX, f64::MIN, f64::MAX, f64::MIN),
            |(a, b, c, d), (x, y)| (a.min(*x), b.max(*x), c.min(*y), d.max(*y)),
        );
        out.push((points.len(), max_x - min_x, max_y - min_y));
    }
    out
}

fn has_path(paths: &[(usize, f64, f64)], vertices: Option<usize>, width: f64, height: f64) -> bool {
    paths.iter().any(|(n, w, h)| {
        vertices.is_none_or(|v| v == *n) && (w - width).abs() < 0.02 && (h - height).abs() < 0.02
    })
}

/// Chamfered and custom pads, symbol pins and symbol graphics, judged by
/// KiCad: its library re-save must keep every one, and its SVG plot must draw
/// them.
#[test]
#[ignore = "requires kicad-cli; run via e2e workflow"]
fn pad_shapes_pins_and_symbol_graphics_survive_kicads_resave_and_plot() {
    let dir = tempfile::tempdir().unwrap();
    let mut mcp = Mcp::spawn(&["library_edit", "library", "pcb_export"]);

    // ── Footprint: two new pads, two edited ones. ──
    let pretty = dir.path().join("qa.pretty");
    std::fs::create_dir(&pretty).unwrap();
    let footprint = pretty.join("C_0603.kicad_mod");
    std::fs::copy(fixture("c_0603_1608metric_kicad10.kicad_mod"), &footprint).unwrap();
    let added = mcp.ok(
        "add_footprint_pad",
        json!({
            "footprint_path": s(&footprint), "number": "5", "type": "smd", "shape": "chamfered_rect",
            "x": 0, "y": 2, "width": 1, "height": 1,
            "chamfer_ratio": 0.25, "chamfer_corners": ["top_left", "bottom_right"]
        }),
    );
    assert_eq!(added["shape"]["shape"], "chamfered_rect", "{added}");
    let added = mcp.ok(
        "add_footprint_pad",
        json!({
            "footprint_path": s(&footprint), "number": "6", "type": "smd", "shape": "custom",
            "x": 2, "y": 2, "width": 0.5, "height": 0.5, "anchor_shape": "circle",
            "primitives": [{ "points": [{ "x": 0, "y": 0 }, { "x": 1, "y": 0 }, { "x": 1, "y": 1 }] }]
        }),
    );
    assert_eq!(added["shape"]["primitive_count"], 1, "{added}");
    let edited = mcp.ok(
        "edit_footprint_pad",
        json!({
            "footprint_path": s(&footprint), "pad_number": "1",
            "shape": "chamfered_rect", "chamfer_corners": ["top_right"], "chamfer_ratio": 0.3
        }),
    );
    assert_eq!(
        edited["pads"][0]["chamfer_corners"],
        json!(["top_right"]),
        "{edited}"
    );
    mcp.ok(
        "edit_footprint_pad",
        json!({
            "footprint_path": s(&footprint), "pad_number": "2", "shape": "custom",
            "primitives": [{ "points": [{ "x": 0, "y": -0.4 }, { "x": 1.5, "y": -0.4 }, { "x": 1.5, "y": 0.4 }, { "x": 0, "y": 0.4 }] }]
        }),
    );
    for (args, field) in [
        (
            json!({ "number": "7", "type": "smd", "shape": "chamfered_rect", "x": 3, "y": 0, "width": 1, "height": 1 }),
            "chamfer_corners",
        ),
        (
            json!({ "number": "7", "type": "smd", "shape": "custom", "x": 3, "y": 0, "width": 1, "height": 1 }),
            "primitives",
        ),
    ] {
        let mut full = args;
        full["footprint_path"] = json!(s(&footprint));
        let refusal = mcp.refused("add_footprint_pad", full);
        assert!(refusal.contains(field), "{refusal}");
    }
    let refusal = mcp.refused(
        "edit_footprint_pad",
        json!({ "footprint_path": s(&footprint), "pad_number": "6", "chamfer_corners": ["top_left"] }),
    );
    assert!(refusal.contains("not a chamfered rectangle"), "{refusal}");

    mcp.ok(
        "upgrade_file_format",
        json!({ "path": s(&pretty), "force": true }),
    );
    let saved = std::fs::read_to_string(&footprint).unwrap();
    for needle in [
        "(pad \"5\" smd roundrect",
        "(chamfer_ratio 0.25)",
        "(chamfer top_left bottom_right)",
        "(pad \"1\" smd roundrect",
        "(chamfer_ratio 0.3)",
        "(chamfer top_right)",
        "(pad \"6\" smd custom",
        "(anchor circle)",
        "(pad \"2\" smd custom",
        "(anchor rect)",
        "(gr_poly",
    ] {
        assert!(
            saved.contains(needle),
            "KiCad's re-save lost {needle}:\n{saved}"
        );
    }
    let plotted = mcp.ok(
        "export_footprint_svg",
        json!({
            "library_path": s(&pretty), "output_dir": s(&dir.path().join("fp-svg")),
            "footprint": "C_0603", "layers": ["F.Cu"]
        }),
    );
    let svg = std::fs::read_to_string(dir.path().join("fp-svg").join(&names(&plotted)[0])).unwrap();
    let paths = svg_paths(&svg);
    assert_eq!(paths.len(), 4, "one path per pad: {paths:?}");
    // Two chamfered corners make a hexagon, one a pentagon.
    assert!(has_path(&paths, Some(6), 1.0, 1.0), "pad 5: {paths:?}");
    assert!(has_path(&paths, Some(5), 0.9, 0.95), "pad 1: {paths:?}");
    // A custom pad is its anchor merged with its polygons.
    assert!(has_path(&paths, None, 1.25, 1.25), "pad 6: {paths:?}");
    assert!(has_path(&paths, None, 1.95, 0.95), "pad 2: {paths:?}");

    // ── Symbol: pins and graphics on a symbol created here. ──
    let library = dir.path().join("qa.kicad_sym");
    mcp.ok(
        "create_symbol",
        json!({
            "library_path": s(&library), "name": "PARTX", "reference_prefix": "U",
            "pins": [
                { "number": "1", "name": "IN", "type": "input", "x": -7.62, "y": 0, "angle": 0 },
                { "number": "2", "name": "OUT", "type": "output", "x": 7.62, "y": 0, "angle": 180 }
            ]
        }),
    );
    let pin = mcp.ok(
        "add_symbol_pin",
        json!({
            "library_path": s(&library), "symbol_name": "PARTX", "number": "3", "name": "EN",
            "type": "input", "style": "inverted", "x": -7.62, "y": -2.54, "angle": 0, "length": 2.54
        }),
    );
    assert_eq!(pin["added_pin"]["style"], "inverted", "{pin}");
    mcp.ok(
        "add_symbol_pin",
        json!({
            "library_path": s(&library), "symbol_name": "PARTX", "number": "4", "name": "HID",
            "type": "power_in", "x": 0, "y": 5.08, "angle": 270, "hidden": true
        }),
    );
    let refusal = mcp.refused(
        "add_symbol_pin",
        json!({
            "library_path": s(&library), "symbol_name": "PARTX", "number": "3", "name": "DUP",
            "type": "input", "x": 0, "y": 0
        }),
    );
    assert!(refusal.contains("already used"), "{refusal}");
    mcp.ok(
        "edit_symbol_pin",
        json!({
            "library_path": s(&library), "symbol_name": "PARTX", "pin_number": "1",
            "name": "VIN", "type": "power_in", "style": "clock", "length": 3.81,
            "x": -8.89, "name_text_size_mm": 1.0, "number_text_size_mm": 0.9
        }),
    );
    mcp.ok(
        "delete_symbol_pin",
        json!({ "library_path": s(&library), "symbol_name": "PARTX", "pin_number": "2" }),
    );
    let circle = mcp.ok(
        "add_symbol_graphic",
        json!({
            "library_path": s(&library), "symbol_name": "PARTX", "type": "circle",
            "center": { "x": 0, "y": 0 }, "radius_mm": 1.27, "stroke_width_mm": 0.254,
            "fill": "color", "fill_color": { "r": 255, "g": 0, "b": 0, "a": 1 }
        }),
    );
    let (unit, body_style) = (circle["unit"].clone(), circle["body_style"].clone());
    mcp.ok(
        "add_symbol_graphic",
        json!({
            "library_path": s(&library), "symbol_name": "PARTX", "type": "text",
            "text": "QA", "at": { "x": 0, "y": -3.81 }, "angle": 90, "text_size_mm": 1.27
        }),
    );
    let arc = mcp.ok(
        "add_symbol_graphic",
        json!({
            "library_path": s(&library), "symbol_name": "PARTX", "type": "arc",
            "start": { "x": -1, "y": 2 }, "mid": { "x": 0, "y": 3 }, "end": { "x": 1, "y": 2 },
            "stroke_width_mm": 0.254, "fill": "none"
        }),
    );
    let refusal = mcp.refused(
        "delete_symbol_graphic",
        json!({
            "library_path": s(&library), "symbol_name": "PARTX", "unit": unit, "body_style": body_style,
            "graphic_index": arc["added"]["graphic_index"], "type": "circle"
        }),
    );
    assert!(refusal.contains("stale"), "{refusal}");
    mcp.ok(
        "delete_symbol_graphic",
        json!({
            "library_path": s(&library), "symbol_name": "PARTX", "unit": unit, "body_style": body_style,
            "graphic_index": arc["added"]["graphic_index"], "type": "arc"
        }),
    );

    // Multi-unit and De Morgan, on a library KiCad wrote.
    let gates = dir.path().join("gates.kicad_sym");
    std::fs::copy(fixture("symbol_edit_kicad10.kicad_sym"), &gates).unwrap();
    let refusal = mcp.refused(
        "edit_symbol_pin",
        json!({ "library_path": s(&gates), "symbol_name": "GATE2", "pin_number": "4", "name": "X" }),
    );
    assert!(refusal.contains("ambiguous_target"), "{refusal}");
    let refusal = mcp.refused(
        "add_symbol_pin",
        json!({ "library_path": s(&gates), "symbol_name": "DERIVED", "number": "9", "name": "X", "type": "input", "x": 0, "y": 0 }),
    );
    assert!(refusal.contains("extends"), "{refusal}");
    mcp.ok(
        "edit_symbol_pin",
        json!({ "library_path": s(&gates), "symbol_name": "GATE2", "pin_number": "4", "unit": 2, "body_style": 2, "name": "A_ALT", "style": "inverted_clock" }),
    );
    mcp.ok(
        "add_symbol_pin",
        json!({ "library_path": s(&gates), "symbol_name": "GATE2", "number": "8", "name": "OE", "type": "input", "x": -7.62, "y": 5.08, "unit": 2, "body_style": 0 }),
    );
    mcp.ok(
        "edit_symbol_pin",
        json!({ "library_path": s(&gates), "symbol_name": "GATE2", "pin_number": "14", "new_unit": 1, "new_body_style": 0 }),
    );

    for path in [&library, &gates] {
        mcp.ok(
            "upgrade_file_format",
            json!({ "path": s(path), "force": true }),
        );
    }
    // KiCad's re-save, read back through Konnect's own reader.
    let listed = mcp.ok(
        "list_symbol_graphics",
        json!({ "library_path": s(&library), "symbol_name": "PARTX" }),
    );
    let units = listed["units"].as_array().unwrap();
    let pins: Vec<&Value> = units
        .iter()
        .flat_map(|u| u["pins"].as_array().unwrap())
        .collect();
    let by_number = |n: &str| {
        *pins
            .iter()
            .find(|p| p["number"] == n)
            .unwrap_or_else(|| panic!("pin {n} lost: {listed}"))
    };
    assert!(
        pins.iter().all(|p| p["number"] != "2"),
        "deleted pin 2 is back: {listed}"
    );
    let vin = by_number("1");
    assert_eq!(
        (
            vin["name"].as_str(),
            vin["type"].as_str(),
            vin["style"].as_str()
        ),
        (Some("VIN"), Some("power_in"), Some("clock")),
        "{vin}"
    );
    assert_eq!(
        (vin["length"].as_f64(), vin["x"].as_f64()),
        (Some(3.81), Some(-8.89)),
        "{vin}"
    );
    assert_eq!(
        (
            vin["name_text_size_mm"].as_f64(),
            vin["number_text_size_mm"].as_f64()
        ),
        (Some(1.0), Some(0.9)),
        "{vin}"
    );
    assert_eq!(by_number("3")["style"], "inverted");
    assert_eq!(by_number("4")["hidden"], true);
    let graphics: Vec<&Value> = units
        .iter()
        .flat_map(|u| u["graphics"].as_array().unwrap())
        .collect();
    assert!(
        graphics.iter().any(|g| g["type"] == "circle"
            && g["fill"] == "color"
            && g["fill_color"]["r"] == 255.0),
        "{listed}"
    );
    assert!(
        graphics
            .iter()
            .any(|g| g["type"] == "text" && g["text"] == "QA" && g["angle"] == 90.0),
        "{listed}"
    );
    assert!(
        graphics.iter().all(|g| g["type"] != "arc"),
        "deleted arc is back: {listed}"
    );

    let gate_list = mcp.ok(
        "list_symbol_graphics",
        json!({ "library_path": s(&gates), "symbol_name": "GATE2" }),
    );
    let placed = |number: &str| -> Vec<(i64, i64, String)> {
        gate_list["units"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|u| u["pins"].as_array().unwrap().iter().map(move |p| (u, p)))
            .filter(|(_, p)| p["number"] == number)
            .map(|(u, p)| {
                (
                    u["unit"].as_i64().unwrap(),
                    u["body_style"].as_i64().unwrap(),
                    p["name"].as_str().unwrap().to_string(),
                )
            })
            .collect()
    };
    assert_eq!(placed("14"), vec![(1, 0, "VCC".to_string())], "{gate_list}");
    assert_eq!(placed("8"), vec![(2, 0, "OE".to_string())], "{gate_list}");
    assert!(
        placed("4").contains(&(2, 2, "A_ALT".to_string())),
        "{gate_list}"
    );

    // KiCad's plot draws what was written.
    let out = dir.path().join("sym-svg");
    let plotted = mcp.ok(
        "export_symbol_svg",
        json!({ "library_path": s(&library), "output_dir": s(&out), "symbol": "PARTX" }),
    );
    let svg: String = names(&plotted)
        .iter()
        .map(|file| std::fs::read_to_string(out.join(file)).unwrap())
        .collect();
    for drawn in [
        "<desc>VIN</desc>",
        "<desc>EN</desc>",
        "<desc>QA</desc>",
        "fill:#FF0000",
    ] {
        assert!(svg.contains(drawn), "KiCad's plot lacks {drawn}");
    }
    for gone in ["<desc>OUT</desc>", "<desc>HID</desc>"] {
        assert!(!svg.contains(gone), "KiCad's plot still draws {gone}");
    }
    let gate_out = dir.path().join("gate-svg");
    let plotted = mcp.ok(
        "export_symbol_svg",
        json!({ "library_path": s(&gates), "output_dir": s(&gate_out), "symbol": "GATE2" }),
    );
    let gate_svg: String = names(&plotted)
        .iter()
        .map(|file| std::fs::read_to_string(gate_out.join(file)).unwrap())
        .collect();
    for drawn in ["<desc>A_ALT</desc>", "<desc>OE</desc>"] {
        assert!(gate_svg.contains(drawn), "KiCad's plot lacks {drawn}");
    }
}

/// A circuit built with the schematic tools, exported by KiCad and simulated
/// by ngspice. Skipped (not failed) where ngspice is not installed.
#[test]
#[ignore = "requires kicad-cli and ngspice; run via e2e workflow"]
fn a_divider_built_with_the_tools_simulates_to_the_expected_voltage() {
    let has_ngspice = [
        "/opt/homebrew/bin/ngspice",
        "/usr/local/bin/ngspice",
        "/usr/bin/ngspice",
    ]
    .iter()
    .any(|path| Path::new(path).is_file())
        || Command::new("ngspice")
            .arg("--version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok();
    if !has_ngspice {
        eprintln!("SKIP: ngspice is not installed");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let schematic = dir.path().join("div.kicad_sch");
    let mut mcp = Mcp::spawn(&[
        "sch_hierarchy",
        "sch_components",
        "sch_wiring",
        "sch_export",
    ]);
    mcp.ok("create_schematic", json!({ "path": s(&schematic) }));
    for (lib_id, reference, value, x, y) in [
        ("Simulation_SPICE:VDC", "V1", "5", 50.8, 76.2),
        ("Device:R", "R1", "10k", 76.2, 63.5),
        ("Device:R", "R2", "30k", 76.2, 88.9),
    ] {
        mcp.ok(
            "add_schematic_component",
            json!({ "schematic": s(&schematic), "lib_id": lib_id, "x": x, "y": y, "reference": reference, "value": value }),
        );
    }
    for (reference, pin, net) in [
        ("V1", "1", "VIN"),
        ("V1", "2", "GND"),
        ("R1", "1", "VIN"),
        ("R1", "2", "OUT"),
        ("R2", "1", "OUT"),
        ("R2", "2", "GND"),
    ] {
        mcp.ok(
            "connect_to_net",
            json!({ "schematic": s(&schematic), "reference": reference, "pin_number": pin, "net": net }),
        );
    }

    // 5 V across 10k + 30k: 3.75 V at the tap, 125 µA from the source.
    let op = mcp.ok(
        "run_spice_simulation",
        json!({ "schematic": s(&schematic), "analysis": "op", "probes": ["/out", "i(V1)"] }),
    );
    let value = |body: &Value, name: &str| -> f64 {
        body["vectors"]
            .as_array()
            .unwrap()
            .iter()
            .find(|vector| vector["name"] == name)
            .unwrap_or_else(|| panic!("no vector {name} in {body}"))["value"]
            .as_f64()
            .unwrap()
    };
    assert!((value(&op, "v(/out)") - 3.75).abs() < 1e-9, "{op}");
    assert!((value(&op, "i(v1)") + 1.25e-4).abs() < 1e-12, "{op}");

    let sweep = mcp.ok(
        "run_spice_simulation",
        json!({
            "schematic": s(&schematic), "analysis": "dc V1 0 4 1",
            "probes": ["/out"], "include_series": true
        }),
    );
    assert_eq!(sweep["point_count"], 5, "{sweep}");
    assert_eq!(
        sweep["vectors"][0]["series"],
        json!([0.0, 0.75, 1.5, 2.25, 3.0])
    );
    assert_eq!(sweep["sweep"]["values"], json!([0.0, 1.0, 2.0, 3.0, 4.0]));

    // Only one plain analysis command is accepted.
    let marker = dir.path().join("INJECTED");
    for analysis in [
        format!("op\nshell touch {}", marker.display()),
        format!("op; shell touch {}", marker.display()),
        "shell ls".to_string(),
        "tran 1u".to_string(),
    ] {
        let refusal = mcp.refused(
            "run_spice_simulation",
            json!({ "schematic": s(&schematic), "analysis": analysis }),
        );
        assert!(refusal.contains("analysis"), "{refusal}");
    }
    assert!(!marker.exists(), "an analysis argument ran a command");
    let refusal = mcp.refused(
        "run_spice_simulation",
        json!({ "schematic": s(&schematic), "analysis": "op", "probes": ["/nope"] }),
    );
    assert!(refusal.contains("not a result vector"), "{refusal}");
}

/// Whether `text` is a complete DXF as kicad-cli writes one: it opens a
/// `SECTION` group, has a header, and closes with the `EOF` group.
fn is_complete_dxf(text: &str) -> bool {
    let lines: Vec<&str> = text.lines().map(str::trim).collect();
    lines.len() > 6
        && lines[0] == "0"
        && lines[1] == "SECTION"
        && lines[3] == "HEADER"
        && lines.iter().rev().find(|line| !line.is_empty()) == Some(&"EOF")
}

/// Whether `text` is a complete PostScript document with one page per sheet.
fn is_complete_postscript(text: &str) -> bool {
    text.starts_with("%!PS-Adobe-3.0")
        && text.contains("%%Pages: 1")
        && text.matches("showpage").count() == 1
        && text.trim_end().ends_with("%%EOF")
}

/// DXF and PostScript plots, judged by what kicad-cli wrote: one complete
/// file per sheet for a hierarchy, one for a single sheet, the root alone on
/// request, options that change the plot, and refusals that write nothing.
#[test]
#[ignore = "requires kicad-cli; run via e2e workflow"]
fn schematic_dxf_and_postscript_plots_come_from_kicad() {
    let dir = tempfile::tempdir().unwrap();
    for name in [
        "single_pin_nets.kicad_sch",
        "single_pin_nets_child.kicad_sch",
    ] {
        std::fs::copy(fixture(name), dir.path().join(name)).unwrap();
    }
    let hierarchy = dir.path().join("single_pin_nets.kicad_sch");
    let single = dir.path().join("rail.kicad_sch");
    std::fs::copy(fixture("power_rail.kicad_sch"), &single).unwrap();
    let mut mcp = Mcp::spawn(&["sch_export"]);

    let file_names = |body: &Value| -> Vec<String> {
        body["files"]
            .as_array()
            .unwrap()
            .iter()
            .map(|file| {
                Path::new(file["path"].as_str().unwrap())
                    .file_name()
                    .unwrap()
                    .to_string_lossy()
                    .to_string()
            })
            .collect()
    };

    for (format, complete) in [
        ("dxf", is_complete_dxf as fn(&str) -> bool),
        ("ps", is_complete_postscript),
    ] {
        // Two sheets: the root and its child, each a complete file.
        let out = dir.path().join(format!("{format}-all"));
        let body = mcp.ok(
            "export_schematic_plot",
            json!({ "schematic": s(&hierarchy), "output_dir": s(&out), "format": format }),
        );
        assert_eq!(
            file_names(&body),
            vec![
                format!("single_pin_nets-Child.{format}"),
                format!("single_pin_nets.{format}")
            ],
            "{body}"
        );
        for file in body["files"].as_array().unwrap() {
            let path = file["path"].as_str().unwrap();
            let text = std::fs::read_to_string(path).unwrap();
            assert!(complete(&text), "{path} is not a complete {format} file");
            assert_eq!(file["bytes"].as_u64().unwrap(), text.len() as u64);
        }
        // KiCad wrote nothing else beside them (no staging left behind).
        assert_eq!(std::fs::read_dir(&out).unwrap().count(), 2);

        // Root sheet only.
        let root = dir.path().join(format!("{format}-root"));
        let body = mcp.ok(
            "export_schematic_plot",
            json!({ "schematic": s(&hierarchy), "output_dir": s(&root), "format": format, "all_sheets": false }),
        );
        assert_eq!(file_names(&body), vec![format!("single_pin_nets.{format}")]);

        // A single-sheet schematic gives one file.
        let one = dir.path().join(format!("{format}-single"));
        let body = mcp.ok(
            "export_schematic_plot",
            json!({ "schematic": s(&single), "output_dir": s(&one), "format": format }),
        );
        assert_eq!(file_names(&body), vec![format!("rail.{format}")]);
        let full = std::fs::read_to_string(one.join(format!("rail.{format}"))).unwrap();
        assert!(complete(&full));

        // The options reach KiCad: without the drawing sheet, in black and
        // white, with a default font and hop-overs, the plot is still complete
        // and smaller than the one with a border and title block.
        let bare = dir.path().join(format!("{format}-bare"));
        let mut options = json!({
            "schematic": s(&single), "output_dir": s(&bare), "format": format,
            "exclude_drawing_sheet": true, "black_and_white": true,
            "default_font": "KiCad Font", "draw_hop_over": true,
            "variables": [{ "name": "REV", "value": "Q" }]
        });
        if format == "ps" {
            options["no_background_color"] = json!(true);
            options["theme"] = json!("_builtin_default");
        }
        mcp.ok("export_schematic_plot", options);
        let stripped = std::fs::read_to_string(bare.join(format!("rail.{format}"))).unwrap();
        assert!(complete(&stripped));
        assert!(
            stripped.len() < full.len(),
            "excluding the drawing sheet did not shrink the {format} plot ({} vs {})",
            stripped.len(),
            full.len()
        );
    }

    // Exporting again replaces the files, as the SVG export does.
    let out = dir.path().join("dxf-all");
    mcp.ok(
        "export_schematic_plot",
        json!({ "schematic": s(&hierarchy), "output_dir": s(&out), "format": "dxf" }),
    );
    assert_eq!(std::fs::read_dir(&out).unwrap().count(), 2);

    // Refusals write nothing, not even the output directory.
    let refused_dir = dir.path().join("refused");
    let refusal = mcp.refused(
        "export_schematic_plot",
        json!({ "schematic": s(&single), "output_dir": s(&refused_dir), "format": "dxf", "no_background_color": true }),
    );
    assert!(refusal.contains("no_background_color"), "{refusal}");
    let refusal = mcp.refused(
        "export_schematic_plot",
        json!({ "schematic": s(&single), "output_dir": s(&refused_dir), "format": "hpgl" }),
    );
    assert!(refusal.contains("format"), "{refusal}");
    let refusal = mcp.refused(
        "export_schematic_plot",
        json!({ "schematic": s(&dir.path().join("missing.kicad_sch")), "output_dir": s(&refused_dir), "format": "ps" }),
    );
    assert!(refusal.contains("not found"), "{refusal}");
    assert!(!refused_dir.exists());

    // HPGL is absent because KiCad 10 itself refuses to plot it.
    let hpgl = Command::new(find_kicad_cli())
        .args(["sch", "export", "hpgl", "--output"])
        .arg(dir.path().join("hpgl"))
        .arg(&single)
        .output()
        .unwrap();
    assert!(!hpgl.status.success());
    let said = format!(
        "{}{}",
        String::from_utf8_lossy(&hpgl.stdout),
        String::from_utf8_lossy(&hpgl.stderr)
    );
    assert!(
        said.to_lowercase().contains("hpgl is no longer supported"),
        "{said}"
    );
}

fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for group in bytes.chunks(3) {
        let n = group.iter().enumerate().fold(0u32, |acc, (i, byte)| {
            acc | u32::from(*byte) << (16 - 8 * i)
        });
        for i in 0..4 {
            if i <= group.len() {
                out.push(ALPHABET[(n >> (18 - 6 * i) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// The `(data …)` payload of the image with `uuid`, chunks joined.
fn embedded_image_data(sheet: &str, uuid: &str) -> Option<String> {
    let at = sheet.find(&format!("(uuid \"{uuid}\")"))?;
    let data = at + sheet[at..].find("(data")?;
    let end = data + sheet[data..].find(')')?;
    Some(
        sheet[data + "(data".len()..end]
            .split('"')
            .skip(1)
            .step_by(2)
            .collect(),
    )
}

/// SVG `<image x= y=` positions, in plot order.
fn svg_image_origins(svg: &str) -> Vec<(f64, f64)> {
    svg.match_indices("<image ")
        .map(|(at, _)| {
            let attr = |name: &str| -> f64 {
                let key = format!("{name}=\"");
                let from = at + svg[at..].find(&key).unwrap() + key.len();
                let to = from + svg[from..].find('"').unwrap();
                svg[from..to].parse().unwrap()
            };
            (attr("x"), attr("y"))
        })
        .collect()
}

/// An embedded image, judged by KiCad: it survives KiCad's own re-save byte
/// for byte, is drawn by the SVG and PDF plotters at the size and place the
/// tool reported, and `batch_delete` removes it by UUID.
#[test]
#[ignore = "requires kicad-cli; run via e2e workflow"]
fn schematic_image_survives_kicads_resave_and_reaches_its_plots() {
    let dir = tempfile::tempdir().unwrap();
    let schematic = dir.path().join("d.kicad_sch");
    std::fs::copy(fixture("power_rail.kicad_sch"), &schematic).unwrap();
    let png = fixture("schematic_image_40x20.png");
    let jpeg = fixture("schematic_image_40x20_72dpi.jpg");
    let mut mcp = Mcp::spawn(&["sch_drawing", "sch_export", "sch_batch", "pcb_export"]);

    // Without a stated resolution a PNG is 300 PPI: 40 px = 3.3867 mm.
    let first = mcp.ok(
        "add_schematic_image",
        json!({ "schematic": s(&schematic), "image": s(&png), "x": 100, "y": 50, "scale": 2 }),
    );
    assert_eq!(first["format"], "png", "{first}");
    assert_eq!(first["ppi"], 300.0);
    assert!((first["width_mm"].as_f64().unwrap() - 6.7733).abs() < 1e-3);
    let second = mcp.ok(
        "add_schematic_image",
        json!({ "schematic": s(&schematic), "image": s(&jpeg), "x": 150, "y": 60 }),
    );
    assert_eq!(second["format"], "jpeg", "{second}");
    assert_eq!(second["ppi"], 72.0);
    assert!((second["width_mm"].as_f64().unwrap() - 14.1111).abs() < 1e-3);
    let ids = [
        first["uuid"].as_str().unwrap().to_string(),
        second["uuid"].as_str().unwrap().to_string(),
    ];

    // Refusals leave the sheet exactly as it was.
    let before = std::fs::read_to_string(&schematic).unwrap();
    let not_an_image = dir.path().join("notes.png");
    std::fs::write(&not_an_image, "not an image").unwrap();
    let refusal = mcp.refused(
        "add_schematic_image",
        json!({ "schematic": s(&schematic), "image": s(&not_an_image), "x": 1, "y": 1 }),
    );
    assert!(refusal.contains("not a PNG or JPEG"), "{refusal}");
    // A PNG cut off after its header: the header reads fine, but KiCad
    // refuses to open a sheet carrying it, so it is refused before writing.
    let truncated = dir.path().join("truncated.png");
    std::fs::write(&truncated, &std::fs::read(&png).unwrap()[..60]).unwrap();
    let refusal = mcp.refused(
        "add_schematic_image",
        json!({ "schematic": s(&schematic), "image": s(&truncated), "x": 1, "y": 1 }),
    );
    assert!(refusal.contains("does not decode"), "{refusal}");
    mcp.refused(
        "add_schematic_image",
        json!({ "schematic": s(&schematic), "image": s(&png), "x": 1, "y": 1, "scale": 0 }),
    );
    let refusal = mcp.refused(
        "add_schematic_image",
        json!({ "schematic": s(&schematic), "image": s(&dir.path().join("absent.png")), "x": 1, "y": 1 }),
    );
    assert!(refusal.contains("not found"), "{refusal}");
    let lock = dir.path().join("~d.kicad_sch.lck");
    std::fs::write(&lock, "{}").unwrap();
    let refusal = mcp.refused(
        "add_schematic_image",
        json!({ "schematic": s(&schematic), "image": s(&png), "x": 1, "y": 1 }),
    );
    assert!(refusal.contains("editor lock"), "{refusal}");
    std::fs::remove_file(&lock).unwrap();
    assert_eq!(std::fs::read_to_string(&schematic).unwrap(), before);

    // KiCad re-saves the sheet; both images keep their UUID and exact bytes,
    // and KiCad writes the block exactly as Konnect did.
    let upgraded = mcp.ok(
        "upgrade_file_format",
        json!({ "path": s(&schematic), "force": true }),
    );
    assert_eq!(upgraded["kind"], "schematic", "{upgraded}");
    let saved = std::fs::read_to_string(&schematic).unwrap();
    for (id, source) in ids.iter().zip([&png, &jpeg]) {
        assert_eq!(
            embedded_image_data(&saved, id).as_deref(),
            Some(base64(&std::fs::read(source).unwrap()).as_str()),
            "KiCad dropped or changed image {id} on re-save"
        );
        let block_start = before.find(&format!("(uuid \"{id}\")")).unwrap();
        let block = &before[before[..block_start].rfind("(image").unwrap()..];
        let block = &block[..block.find("\n\t)").unwrap() + 3];
        assert!(
            saved.contains(block),
            "KiCad rewrote the image block:\n{block}"
        );
    }

    // KiCad plots both images, centred where the tool said, at its size.
    mcp.ok(
        "export_schematic_svg",
        json!({ "schematic": s(&schematic), "output": s(&dir.path().join("o.svg")) }),
    );
    let svg = std::fs::read_to_string(dir.path().join("d.svg")).unwrap();
    let origins = svg_image_origins(&svg);
    assert_eq!(origins.len(), 2, "KiCad did not plot both images");
    for body in [&first, &second] {
        let corner = (
            body["bounding_box"]["x1"].as_f64().unwrap(),
            body["bounding_box"]["y1"].as_f64().unwrap(),
        );
        assert!(
            origins
                .iter()
                .any(|(x, y)| (x - corner.0).abs() < 0.01 && (y - corner.1).abs() < 0.01),
            "no plotted image starts at {corner:?}: {origins:?}"
        );
    }
    let pdf = dir.path().join("d.pdf");
    mcp.ok(
        "export_schematic_pdf",
        json!({ "schematic": s(&schematic), "output": s(&pdf) }),
    );
    let pdf_bytes = std::fs::read(&pdf).unwrap();
    let image_objects = pdf_bytes
        .windows(b"/Subtype /Image".len())
        .filter(|window| *window == b"/Subtype /Image")
        .count();
    assert_eq!(image_objects, 2, "KiCad's PDF does not carry both images");

    // batch_delete removes an image by UUID, and KiCad stops drawing it.
    mcp.ok(
        "batch_delete",
        json!({ "schematic": s(&schematic), "uuids": [ids[0]] }),
    );
    let saved = std::fs::read_to_string(&schematic).unwrap();
    assert!(!saved.contains(&ids[0]) && saved.contains(&ids[1]));
    mcp.ok(
        "export_schematic_svg",
        json!({ "schematic": s(&schematic), "output": s(&dir.path().join("o.svg")) }),
    );
    let svg = std::fs::read_to_string(dir.path().join("d.svg")).unwrap();
    assert_eq!(svg_image_origins(&svg).len(), 1);
}

/// A bus labelled `{USB}` with wires labelled DP and DM entering it. Whether
/// those nets belong to the bus depends only on the `USB` alias in the
/// project file.
const ALIAS_BUS_SHEET: &str = r#"(kicad_sch
	(version 20260306)
	(generator "eeschema")
	(generator_version "10.0")
	(uuid "a0000000-0000-0000-0000-000000000001")
	(paper "A4")
	(lib_symbols)
	(bus (pts (xy 50.8 50.8) (xy 101.6 50.8)) (stroke (width 0) (type default)) (uuid "a0000000-0000-0000-0000-000000000002"))
	(bus_entry (at 71.12 50.8) (size 2.54 2.54) (stroke (width 0) (type default)) (uuid "a0000000-0000-0000-0000-000000000003"))
	(bus_entry (at 81.28 50.8) (size 2.54 2.54) (stroke (width 0) (type default)) (uuid "a0000000-0000-0000-0000-000000000004"))
	(wire (pts (xy 73.66 53.34) (xy 73.66 63.5)) (stroke (width 0) (type default)) (uuid "a0000000-0000-0000-0000-000000000005"))
	(wire (pts (xy 83.82 53.34) (xy 83.82 63.5)) (stroke (width 0) (type default)) (uuid "a0000000-0000-0000-0000-000000000006"))
	(label "{USB}" (at 55.88 50.8 0) (effects (font (size 1.27 1.27)) (justify left bottom)) (uuid "a0000000-0000-0000-0000-000000000007"))
	(label "DP" (at 73.66 58.42 90) (effects (font (size 1.27 1.27)) (justify left bottom)) (uuid "a0000000-0000-0000-0000-000000000008"))
	(label "DM" (at 83.82 58.42 90) (effects (font (size 1.27 1.27)) (justify left bottom)) (uuid "a0000000-0000-0000-0000-000000000009"))
	(sheet_instances (path "/" (page "1")))
)
"#;

/// A bus alias written by `set_bus_alias` changes what KiCad's ERC decides:
/// a net entering a bus labelled `{USB}` is a member of that bus exactly when
/// the alias defines it.
#[test]
#[ignore = "requires kicad-cli; run via e2e workflow"]
fn bus_alias_decides_kicads_bus_membership() {
    let dir = tempfile::tempdir().unwrap();
    let schematic = dir.path().join("bus.kicad_sch");
    std::fs::write(&schematic, ALIAS_BUS_SHEET).unwrap();
    std::fs::write(
        dir.path().join("bus.kicad_pro"),
        r#"{"meta":{"filename":"bus.kicad_pro","version":3}}"#,
    )
    .unwrap();
    let mut mcp = Mcp::spawn(&["sch_drawing", "sch_export"]);

    // The nets KiCad reports as entering the bus without being members of it.
    let outsiders = |mcp: &mut Mcp| -> Vec<String> {
        let erc = mcp.ok(
            "run_erc",
            json!({ "schematic": s(&schematic), "severity": "info" }),
        );
        let mut nets: Vec<String> = erc["violations"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|violation| violation["rule"] == "net_not_bus_member")
            .map(|violation| {
                let text = violation["description"].as_str().unwrap();
                text.split_whitespace().nth(1).unwrap().to_string()
            })
            .collect();
        nets.sort();
        nets
    };

    assert_eq!(outsiders(&mut mcp), vec!["/DM", "/DP"], "no alias defined");
    mcp.ok(
        "set_bus_alias",
        json!({ "schematic": s(&schematic), "name": "USB", "members": ["DP"] }),
    );
    assert_eq!(outsiders(&mut mcp), vec!["/DM"], "alias USB = DP");
    mcp.ok(
        "set_bus_alias",
        json!({ "schematic": s(&schematic), "name": "USB", "members": ["DP", "DM"] }),
    );
    assert!(outsiders(&mut mcp).is_empty(), "alias USB = DP, DM");
    mcp.ok(
        "set_bus_alias",
        json!({ "schematic": s(&schematic), "name": "USB", "members": [] }),
    );
    assert_eq!(outsiders(&mut mcp), vec!["/DM", "/DP"], "alias removed");
}
