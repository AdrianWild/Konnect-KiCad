//! Writing routed copper into a copy of the board text.

use super::planner::{NewTrack, NewVia};
use konnect_sexp::net::{net_ref_for_write, NetRef};
use std::collections::HashMap;

/// Quote a string for an S-expression.
fn quoted(text: &str) -> String {
    format!("\"{}\"", text.replace('\\', "\\\\").replace('"', "\\\""))
}

/// A coordinate rounded to the nanometre, without trailing zeros.
fn number(value: f64) -> String {
    let rounded = (value * 1e6).round() / 1e6;
    let text = format!("{rounded:.6}");
    let text = text.trim_end_matches('0').trim_end_matches('.');
    if text == "-0" {
        "0".into()
    } else {
        text.to_string()
    }
}

/// Insert the tracks and vias before the board's closing parenthesis.
/// Nets are written the way this board's format names them. Fails when a net
/// cannot be referenced (an older-format board that does not declare it).
pub(crate) fn add_copper(
    text: &str,
    tracks: &[NewTrack],
    vias: &[NewVia],
    first: &str,
    last: &str,
) -> Result<String, String> {
    let tree = konnect_sexp::parse_sexp(text).map_err(|e| format!("cannot parse board: {e}"))?;
    let mut refs: HashMap<&str, String> = HashMap::new();
    for net in tracks
        .iter()
        .map(|t| &t.net)
        .chain(vias.iter().map(|v| &v.net))
    {
        if refs.contains_key(net.as_str()) {
            continue;
        }
        let node = match net_ref_for_write(&tree, net) {
            Some(NetRef::ByName(name)) => format!("(net {})", quoted(&name)),
            Some(NetRef::ById { id, .. }) => format!("(net {id})"),
            None => return Err(format!("the board does not declare net {net}")),
        };
        refs.insert(net.as_str(), node);
    }
    let close = text
        .rfind(')')
        .ok_or_else(|| "the board text has no closing parenthesis".to_string())?;
    let mut added = String::new();
    for t in tracks {
        added.push_str(&format!(
            "\t(segment\n\t\t(start {} {})\n\t\t(end {} {})\n\t\t(width {})\n\t\t(layer {})\n\t\t{}\n\t\t(uuid \"{}\")\n\t)\n",
            number(t.start.0),
            number(t.start.1),
            number(t.end.0),
            number(t.end.1),
            number(t.width),
            quoted(&t.layer),
            refs[t.net.as_str()],
            uuid::Uuid::new_v4()
        ));
    }
    for v in vias {
        added.push_str(&format!(
            "\t(via\n\t\t(at {} {})\n\t\t(size {})\n\t\t(drill {})\n\t\t(layers {} {})\n\t\t{}\n\t\t(uuid \"{}\")\n\t)\n",
            number(v.at.0),
            number(v.at.1),
            number(v.size),
            number(v.drill),
            quoted(first),
            quoted(last),
            refs[v.net.as_str()],
            uuid::Uuid::new_v4()
        ));
    }
    let mut out = String::with_capacity(text.len() + added.len());
    out.push_str(&text[..close]);
    out.push_str(&added);
    out.push_str(&text[close..]);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_segments_and_vias_that_read_back() {
        let text = "(kicad_pcb (version 20260206)\n  (layers (0 \"F.Cu\" signal) (2 \"B.Cu\" signal))\n  (segment (start 0 0) (end 1 0) (width 0.2) (layer \"F.Cu\") (net \"A\"))\n)\n";
        let tracks = [NewTrack {
            net: "/USB/D+".into(),
            layer: "B.Cu".into(),
            start: (1.25, 2.0),
            end: (3.0000004, 2.5),
            width: 0.12,
        }];
        let vias = [NewVia {
            net: "/USB/D+".into(),
            at: (3.0, 2.5),
            size: 0.5,
            drill: 0.2,
        }];
        let out = add_copper(text, &tracks, &vias, "F.Cu", "B.Cu").unwrap();
        let tree = konnect_sexp::parse_sexp(&out).unwrap();
        let segments = konnect_sexp::board::tracks(&tree).items;
        assert_eq!(segments.len(), 2);
        assert_eq!(segments[1].net.as_deref(), Some("/USB/D+"));
        assert_eq!(segments[1].x2, 3.0);
        let vias = konnect_sexp::board::vias(&tree).items;
        assert_eq!(vias.len(), 1);
        assert_eq!(vias[0].layers, vec!["F.Cu", "B.Cu"]);
        assert_eq!(number(-0.0000001), "0");
        assert_eq!(number(101.6), "101.6");
    }

    #[test]
    fn legacy_boards_use_net_numbers() {
        let text = "(kicad_pcb (version 20240108) (net 0 \"\") (net 7 \"SIG\"))";
        let tracks = [NewTrack {
            net: "SIG".into(),
            layer: "F.Cu".into(),
            start: (0.0, 0.0),
            end: (1.0, 0.0),
            width: 0.2,
        }];
        let out = add_copper(text, &tracks, &[], "F.Cu", "B.Cu").unwrap();
        assert!(out.contains("(net 7)"));
        let missing = NewTrack {
            net: "NOPE".into(),
            ..tracks[0].clone()
        };
        assert!(add_copper(text, &[missing], &[], "F.Cu", "B.Cu").is_err());
    }
}
