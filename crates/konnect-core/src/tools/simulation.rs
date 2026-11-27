//! SPICE simulation of a schematic: KiCad exports the netlist, ngspice runs
//! one analysis in batch mode, and the result vectors are read back.
//!
//! kicad-cli has no simulate command and KiCad's own simulator is GUI-only,
//! so the simulator here is an external `ngspice` executable. The netlist is
//! always KiCad's (`sch export netlist --format spice`), so what is simulated
//! is what the schematic's symbols and `Sim.*` fields describe — not a second
//! opinion about the circuit.
//!
//! The tool is registered in the `sch_export` toolset.

use crate::mcp::protocol::CallToolResult;
use crate::tool;
use crate::tools::{get_path, invalid_arg, require_str, ToolContext, ToolDef};
use serde_json::{json, Value};
use std::path::PathBuf;
use std::time::Duration;

const ANALYSES: &[&str] = &["op", "tran", "ac", "dc", "noise", "tf"];
const DEFAULT_MAX_POINTS: usize = 200;
const MAX_POINTS_LIMIT: usize = 5000;

pub(crate) fn tools() -> Vec<ToolDef> {
    vec![tool!(
        "run_spice_simulation",
        "Simulate a schematic with ngspice and return the results. KiCad exports the SPICE \
         netlist from the schematic (so the symbols' values and Sim.* fields decide the \
         models), ngspice runs one analysis in batch mode, and each result vector is \
         summarised: its value for an operating point, or first/last/min/max — and, when \
         asked, the sampled curve — for a sweep. Use it to check a divider or bias point, a \
         filter's corner, a regulator's start-up or a supply's ripple before layout. \
         Requires an `ngspice` executable (e.g. `brew install ngspice`, `apt install \
         ngspice`); kicad-cli cannot simulate. Sources need a simulation symbol \
         (`Simulation_SPICE:VDC`, `VSIN`, `VPULSE`, …) and the circuit needs a net named \
         GND or 0. An AC analysis needs a source with an AC magnitude (e.g. `VSIN`): with \
         only DC sources every AC result is zero.",
        json!({
            "type": "object",
            "properties": {
                "schematic": { "type": "string", "description": "Path to the root .kicad_sch file" },
                "analysis": { "type": "string", "description": "One ngspice analysis command: 'op'; 'tran 1u 10m' (step, stop); 'ac dec 20 10 1meg' (points/decade, start Hz, stop Hz); 'dc V1 0 5 0.1' (source, start, stop, step); 'tf v(/out) V1'." },
                "probes": { "type": "array", "items": { "type": "string" }, "description": "Vectors to report, e.g. '/out', 'v(/out)', 'i(V1)' or 'v1#branch'. Net names are as KiCad writes them, usually with a leading '/'. Default: every vector." },
                "include_series": { "type": "boolean", "default": false, "description": "Also return each reported vector's curve, evenly sampled to at most max_points" },
                "max_points": { "type": "integer", "minimum": 2, "maximum": 5000, "default": 200, "description": "Sample limit per curve when include_series is set" },
                "timeout_seconds": { "type": "integer", "minimum": 1, "maximum": 3600, "default": 120 },
                "ngspice_path": { "type": "string", "description": "Path to the ngspice executable. Default: found on PATH or in the usual install locations." }
            },
            "required": ["schematic", "analysis"]
        }),
        |args, ctx| async move { handle_run_spice_simulation(args, ctx).await }
    )]
}

/// Locate ngspice: the caller's path, then PATH, then the usual places.
fn find_ngspice(explicit: Option<&str>) -> Option<PathBuf> {
    if let Some(path) = explicit {
        let path = PathBuf::from(path);
        return path.is_file().then_some(path);
    }
    let name = if cfg!(windows) {
        "ngspice.exe"
    } else {
        "ngspice"
    };
    let on_path = std::env::var_os("PATH")
        .into_iter()
        .flat_map(|paths| std::env::split_paths(&paths).collect::<Vec<_>>())
        .map(|dir| dir.join(name));
    let usual = [
        "/opt/homebrew/bin/ngspice",
        "/usr/local/bin/ngspice",
        "/usr/bin/ngspice",
        "C:\\Program Files\\Spice64\\bin\\ngspice.exe",
        "C:\\Spice64\\bin\\ngspice.exe",
    ]
    .into_iter()
    .map(PathBuf::from);
    on_path.chain(usual).find(|candidate| candidate.is_file())
}

/// One analysis command, proven to be exactly that: a known analysis word
/// followed by plain value tokens. Anything that could end the line or start
/// another ngspice command is refused, so the request cannot run `shell` or
/// write files of its own.
fn checked_analysis(analysis: &str) -> Result<String, String> {
    if analysis.contains(['\n', '\r', ';']) {
        return Err("expected exactly one analysis command on one line".to_string());
    }
    let trimmed = analysis.trim().trim_start_matches('.');
    let mut words = trimmed.split_whitespace();
    let Some(kind) = words.next() else {
        return Err("expected an analysis command such as 'op' or 'tran 1u 10m'".to_string());
    };
    let kind = kind.to_ascii_lowercase();
    if !ANALYSES.contains(&kind.as_str()) {
        return Err(format!(
            "'{kind}' is not a supported analysis; expected one of {}",
            ANALYSES.join(", ")
        ));
    }
    let mut command = kind.clone();
    for word in words {
        let plain = word.chars().all(|c| {
            c.is_ascii_alphanumeric()
                || matches!(c, '.' | '+' | '-' | '_' | '#' | '(' | ')' | '/' | ',')
        });
        if !plain {
            return Err(format!(
                "'{word}' contains characters an analysis argument cannot have"
            ));
        }
        command.push(' ');
        command.push_str(word);
    }
    let argument_count = command.split_whitespace().count() - 1;
    // (fewest, most) arguments each analysis takes.
    let (needed, allowed) = match kind.as_str() {
        "op" => (0, 0),
        "tran" => (2, 5),
        "tf" => (2, 2),
        "ac" => (4, 4),
        "dc" => (4, 8),
        _ => (3, 6),
    };
    if argument_count > allowed {
        return Err(format!(
            "'{kind}' takes at most {allowed} argument(s), got {argument_count}"
        ));
    }
    if argument_count < needed {
        return Err(format!(
            "'{kind}' needs at least {needed} argument(s), e.g. {}",
            match kind.as_str() {
                "tran" => "'tran 1u 10m'",
                "ac" => "'ac dec 20 10 1meg'",
                "dc" => "'dc V1 0 5 0.1'",
                "tf" => "'tf v(/out) V1'",
                _ => "see the ngspice manual",
            }
        ));
    }
    Ok(command)
}

/// A result plot read from an ASCII rawfile: variable names and types, and
/// one row of values per point. Complex values are kept as (re, im).
#[derive(Debug, PartialEq)]
struct RawPlot {
    name: String,
    complex: bool,
    variables: Vec<(String, String)>,
    points: Vec<Vec<(f64, f64)>>,
}

/// Parse the last plot of an ngspice ASCII rawfile.
fn parse_ascii_raw(text: &str) -> Result<RawPlot, String> {
    // A rawfile may hold several plots; the analysis asked for is the last.
    let start = text.rfind("Title:").ok_or("rawfile has no plot")?;
    let mut lines = text[start..].lines();
    let (mut name, mut complex, mut variable_count, mut point_count) =
        (String::new(), false, 0usize, 0usize);
    for line in lines.by_ref() {
        if let Some(value) = line.strip_prefix("Plotname:") {
            name = value.trim().to_string();
        } else if let Some(value) = line.strip_prefix("Flags:") {
            complex = value.contains("complex");
        } else if let Some(value) = line.strip_prefix("No. Variables:") {
            variable_count = value.trim().parse().map_err(|_| "bad variable count")?;
        } else if let Some(value) = line.strip_prefix("No. Points:") {
            point_count = value.trim().parse().map_err(|_| "bad point count")?;
        } else if line.starts_with("Variables:") {
            break;
        }
    }
    if variable_count == 0 {
        return Err("rawfile declares no variables".to_string());
    }
    let mut variables = Vec::with_capacity(variable_count);
    for _ in 0..variable_count {
        let line = lines
            .next()
            .ok_or("rawfile ends inside the variable list")?;
        let mut fields = line.split_whitespace();
        let (_, Some(variable), kind) = (fields.next(), fields.next(), fields.next()) else {
            return Err(format!("unreadable variable line: {line:?}"));
        };
        variables.push((variable.to_string(), kind.unwrap_or("").to_string()));
    }
    let values_header = lines.next().unwrap_or("");
    if !values_header.starts_with("Values:") {
        return Err("rawfile has no Values section (is it binary?)".to_string());
    }
    let number = |token: &str| -> Result<(f64, f64), String> {
        let parse = |part: &str| {
            part.trim()
                .parse::<f64>()
                .map_err(|_| format!("bad number {part:?}"))
        };
        match token.split_once(',') {
            Some((re, im)) => Ok((parse(re)?, parse(im)?)),
            None => Ok((parse(token)?, 0.0)),
        }
    };
    // Each point is: "<index> <value0>" then one value per remaining variable.
    let mut tokens = lines.flat_map(str::split_whitespace);
    let mut points = Vec::with_capacity(point_count);
    for _ in 0..point_count {
        tokens.next().ok_or("rawfile ends inside the values")?;
        let mut row = Vec::with_capacity(variable_count);
        for _ in 0..variable_count {
            row.push(number(tokens.next().ok_or("rawfile ends inside a point")?)?);
        }
        points.push(row);
    }
    Ok(RawPlot {
        name,
        complex,
        variables,
        points,
    })
}

/// Whether a caller's probe names this rawfile variable. `/out`, `v(/out)`
/// and `V(/OUT)` all name `v(/out)`; `i(V1)` names `i(v1)` or `v1#branch`.
fn probe_matches(probe: &str, variable: &str) -> bool {
    let probe = probe.trim().to_ascii_lowercase();
    let variable = variable.to_ascii_lowercase();
    let unwrap = |text: &str, kind: char| -> Option<String> {
        text.strip_prefix(kind)
            .and_then(|rest| rest.strip_prefix('('))
            .and_then(|rest| rest.strip_suffix(')'))
            .map(String::from)
    };
    if probe == variable {
        return true;
    }
    let variable_net = unwrap(&variable, 'v').unwrap_or_else(|| variable.clone());
    let probe_net = unwrap(&probe, 'v').unwrap_or_else(|| probe.clone());
    if probe_net == variable_net {
        return true;
    }
    // A current: i(V1) <-> v1#branch.
    match (unwrap(&probe, 'i'), variable.strip_suffix("#branch")) {
        (Some(source), Some(branch)) => source == branch,
        _ => unwrap(&probe, 'i').is_some_and(|source| unwrap(&variable, 'i') == Some(source)),
    }
}

fn magnitude((re, im): (f64, f64)) -> f64 {
    if im == 0.0 {
        re
    } else {
        (re * re + im * im).sqrt()
    }
}

fn round(value: f64) -> Value {
    if value.is_finite() {
        // Twelve significant digits: enough for any SPICE result, and free
        // of binary noise.
        json!(format!("{value:.11e}").parse::<f64>().unwrap_or(value))
    } else {
        Value::Null
    }
}

async fn handle_run_spice_simulation(
    args: &Value,
    ctx: &ToolContext,
) -> anyhow::Result<CallToolResult> {
    let schematic = get_path(args, "schematic")?;
    if !schematic.is_file() {
        return Ok(invalid_arg("schematic", "file does not exist"));
    }
    let analysis = match require_str(args, "analysis") {
        Ok(analysis) => match checked_analysis(analysis) {
            Ok(analysis) => analysis,
            Err(reason) => return Ok(invalid_arg("analysis", &reason)),
        },
        Err(error) => return Ok(error),
    };
    let probes: Vec<String> = match args.get("probes") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(items)) => {
            let mut probes = Vec::new();
            for item in items {
                match item.as_str().filter(|p| !p.trim().is_empty()) {
                    Some(probe) => probes.push(probe.to_string()),
                    None => return Ok(invalid_arg("probes", "every entry must be a vector name")),
                }
            }
            probes
        }
        Some(_) => return Ok(invalid_arg("probes", "expected an array of vector names")),
    };
    let include_series = match args.get("include_series") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(include)) => *include,
        Some(_) => return Ok(invalid_arg("include_series", "expected true or false")),
    };
    let max_points = match args.get("max_points") {
        None | Some(Value::Null) => DEFAULT_MAX_POINTS,
        Some(value) => match value.as_u64().map(|n| n as usize) {
            Some(n) if (2..=MAX_POINTS_LIMIT).contains(&n) => n,
            _ => {
                return Ok(invalid_arg(
                    "max_points",
                    "expected an integer from 2 to 5000",
                ))
            }
        },
    };
    let timeout = match args.get("timeout_seconds") {
        None | Some(Value::Null) => 120,
        Some(value) => match value.as_u64() {
            Some(seconds) if (1..=3600).contains(&seconds) => seconds,
            _ => {
                return Ok(invalid_arg(
                    "timeout_seconds",
                    "expected an integer from 1 to 3600",
                ))
            }
        },
    };
    let explicit = match args.get("ngspice_path") {
        None | Some(Value::Null) => None,
        Some(Value::String(path)) => Some(path.as_str()),
        Some(_) => return Ok(invalid_arg("ngspice_path", "expected a string")),
    };
    let Some(ngspice) = find_ngspice(explicit) else {
        return Ok(CallToolResult::error(
            "ngspice was not found. Install it (macOS: `brew install ngspice`; Debian/Ubuntu: \
             `apt install ngspice`; Windows: ngspice.sourceforge.io) or pass `ngspice_path`. \
             KiCad's bundled simulator is a library used by its GUI and cannot be run from here.",
        ));
    };

    // KiCad writes the netlist; nothing here second-guesses the circuit.
    let scratch = tempfile::tempdir()?;
    let netlist_path = scratch.path().join("circuit.cir");
    super::cli::export_netlist_with_extra(
        &ctx.config.kicad_cli,
        &schematic,
        &netlist_path,
        "spice",
        &[],
    )
    .await?;
    let netlist = tokio::fs::read_to_string(&netlist_path).await?;
    let body = netlist
        .trim_end()
        .strip_suffix(".end")
        .unwrap_or(netlist.trim_end())
        .trim_end();
    let deck = format!(
        "{body}\n.control\nset filetype=ascii\n{analysis}\nwrite result.raw\n.endc\n.end\n"
    );
    let deck_path = scratch.path().join("run.cir");
    tokio::fs::write(&deck_path, &deck).await?;

    let run = tokio::time::timeout(
        Duration::from_secs(timeout),
        tokio::process::Command::new(&ngspice)
            .arg("-b")
            .arg("run.cir")
            .current_dir(scratch.path())
            .stdin(std::process::Stdio::null())
            .output(),
    )
    .await;
    let output = match run {
        Err(_) => {
            return Ok(CallToolResult::error(format!(
                "ngspice did not finish within {timeout} s; the simulation was abandoned. Use a shorter analysis or raise timeout_seconds."
            )))
        }
        Ok(result) => result?,
    };
    let log = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let notable: Vec<&str> = log
        .lines()
        .map(str::trim)
        .filter(|line| {
            let lower = line.to_ascii_lowercase();
            lower.contains("error")
                || lower.contains("warning")
                || lower.contains("singular")
                || lower.contains("no such")
                || lower.contains("unknown")
                || lower.contains("aborted")
        })
        .take(20)
        .collect();
    let raw_path = scratch.path().join("result.raw");
    let raw = tokio::fs::read_to_string(&raw_path).await.ok();
    let Some(raw) = raw.filter(|raw| !raw.trim().is_empty()) else {
        let tail: Vec<&str> = log
            .lines()
            .rev()
            .take(25)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        return Ok(CallToolResult::error(format!(
            "ngspice produced no results for '{analysis}' (exit {}). Its output:\n{}\n\nThe netlist KiCad exported:\n{}",
            output.status.code().unwrap_or(-1),
            tail.join("\n"),
            netlist.trim()
        )));
    };
    let plot = match parse_ascii_raw(&raw) {
        Ok(plot) => plot,
        Err(reason) => {
            return Ok(CallToolResult::error(format!(
                "ngspice ran but its result file could not be read: {reason}"
            )))
        }
    };

    // Which variables to report: every one, or the ones the probes name.
    let mut selected: Vec<usize> = Vec::new();
    if probes.is_empty() {
        selected.extend(0..plot.variables.len());
    } else {
        for probe in &probes {
            let matches: Vec<usize> = plot
                .variables
                .iter()
                .enumerate()
                .filter(|(_, (name, _))| probe_matches(probe, name))
                .map(|(index, _)| index)
                .collect();
            if matches.is_empty() {
                return Ok(invalid_arg(
                    "probes",
                    &format!(
                        "'{probe}' is not a result vector. Available: {}",
                        plot.variables
                            .iter()
                            .map(|(n, _)| n.as_str())
                            .collect::<Vec<_>>()
                            .join(", ")
                    ),
                ));
            }
            for index in matches {
                if !selected.contains(&index) {
                    selected.push(index);
                }
            }
        }
    }
    let point_count = plot.points.len();
    let single = point_count == 1;
    // The sweep variable is the first one (time, frequency, the swept source).
    let sample: Vec<usize> = if point_count <= max_points {
        (0..point_count).collect()
    } else {
        (0..max_points)
            .map(|i| i * (point_count - 1) / (max_points - 1))
            .collect()
    };
    let mut vectors = Vec::new();
    for index in selected {
        let (name, kind) = &plot.variables[index];
        let column: Vec<f64> = plot
            .points
            .iter()
            .map(|row| magnitude(row[index]))
            .collect();
        let mut vector = json!({ "name": name, "type": kind });
        if single {
            vector["value"] = round(column[0]);
        } else if !column.is_empty() {
            let (mut low, mut high) = (f64::INFINITY, f64::NEG_INFINITY);
            for value in &column {
                low = low.min(*value);
                high = high.max(*value);
            }
            vector["first"] = round(column[0]);
            vector["last"] = round(column[point_count - 1]);
            vector["min"] = round(low);
            vector["max"] = round(high);
            if include_series {
                vector["series"] =
                    json!(sample.iter().map(|i| round(column[*i])).collect::<Vec<_>>());
            }
        }
        vectors.push(vector);
    }
    let mut body = json!({
        "schematic": schematic.display().to_string(),
        "analysis": analysis,
        "plot": plot.name,
        "point_count": point_count,
        "complex": plot.complex,
        "vectors": vectors,
        "simulator": ngspice.display().to_string(),
        "netlist": netlist.trim()
    });
    if plot.complex {
        body["note"] = json!("AC results are complex; values are magnitudes.");
    }
    if include_series && !single {
        let (sweep_name, _) = &plot.variables[0];
        body["sweep"] = json!({
            "name": sweep_name,
            "values": sample.iter().map(|i| round(plot.points[*i][0].0)).collect::<Vec<_>>(),
            "sampled": point_count > max_points
        });
    }
    if !notable.is_empty() {
        body["simulator_messages"] = json!(notable);
    }
    Ok(CallToolResult::json(&body))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_one_plain_analysis_command_is_accepted() {
        assert_eq!(checked_analysis("op").unwrap(), "op");
        assert_eq!(checked_analysis(".TRAN 1u 10m").unwrap(), "tran 1u 10m");
        assert_eq!(
            checked_analysis("ac dec 20 10 1meg").unwrap(),
            "ac dec 20 10 1meg"
        );
        assert_eq!(checked_analysis("dc V1 0 5 0.1").unwrap(), "dc V1 0 5 0.1");
        assert_eq!(checked_analysis("tf v(/out) V1").unwrap(), "tf v(/out) V1");
        for bad in [
            "",
            "shell rm -rf x",
            "op\nshell ls",
            "op shell touch /tmp/x",
            "ac dec 10 1 1meg extra",
            "tran 1u 10m; shell ls",
            "tran 1u",
            "ac dec 10",
            "write /etc/passwd",
            "tran 1u 10m > out",
            "dc V1 0 5 `id`",
            "tran $(x) 1",
        ] {
            assert!(checked_analysis(bad).is_err(), "accepted {bad:?}");
        }
    }

    const OP_RAW: &str = "Title: KiCad schematic\nDate: now\nPlotname: Operating Point\nFlags: real\nNo. Variables: 3\nNo. Points: 1\nVariables:\n\t0\tv(/out)\tvoltage\n\t1\tv(/vin)\tvoltage\n\t2\ti(v1)\tcurrent\nValues:\n 0\t2.500000000000000e+00\n\t5.000000000000000e+00\n\t-2.500000000000000e-04\n\n";

    #[test]
    fn an_operating_point_rawfile_is_read() {
        let plot = parse_ascii_raw(OP_RAW).unwrap();
        assert_eq!(plot.name, "Operating Point");
        assert!(!plot.complex);
        assert_eq!(
            plot.variables[0],
            ("v(/out)".to_string(), "voltage".to_string())
        );
        assert_eq!(
            plot.points,
            vec![vec![(2.5, 0.0), (5.0, 0.0), (-2.5e-4, 0.0)]]
        );
    }

    #[test]
    fn a_complex_sweep_rawfile_is_read_and_the_last_plot_wins() {
        let ac = "Title: t\nPlotname: AC Analysis\nFlags: complex\nNo. Variables: 2\nNo. Points: 2\nVariables:\n\t0\tfrequency\tfrequency grid=3\n\t1\tv(/out)\tvoltage\nValues:\n 0\t1.0e+01,0.0e+00\n\t3.0e+00,4.0e+00\n\n 1\t1.0e+02,0.0e+00\n\t0.0e+00,-1.0e+00\n";
        let plot = parse_ascii_raw(&format!("{OP_RAW}{ac}")).unwrap();
        assert_eq!(plot.name, "AC Analysis");
        assert!(plot.complex);
        assert_eq!(plot.points.len(), 2);
        assert_eq!(magnitude(plot.points[0][1]), 5.0);
        assert_eq!(magnitude(plot.points[1][1]), 1.0);
    }

    #[test]
    fn a_truncated_or_binary_rawfile_is_an_error() {
        assert!(parse_ascii_raw("nothing here").is_err());
        assert!(parse_ascii_raw(&OP_RAW.replace("Values:", "Binary:")).is_err());
        assert!(parse_ascii_raw(&OP_RAW[..OP_RAW.len() - 40]).is_err());
    }

    #[test]
    fn probes_name_vectors_the_way_people_write_them() {
        for (probe, variable) in [
            ("/out", "v(/out)"),
            ("v(/out)", "v(/out)"),
            ("V(/OUT)", "v(/out)"),
            ("i(V1)", "v1#branch"),
            ("i(v1)", "i(v1)"),
            ("v1#branch", "v1#branch"),
            ("time", "time"),
        ] {
            assert!(
                probe_matches(probe, variable),
                "{probe} should name {variable}"
            );
        }
        assert!(!probe_matches("/in", "v(/out)"));
        assert!(!probe_matches("i(V2)", "v1#branch"));
    }
}
