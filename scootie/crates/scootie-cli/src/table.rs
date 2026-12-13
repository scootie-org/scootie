//! ANSI-aware aligned key/value and column output for `scootie-cli`.
//!
//! Every block aligns against its longest visible key (ignoring ANSI CSI escape
//! sequences), with exactly two spaces after the widest key and zero trailing
//! whitespace on any line.

use crate::style::{visible_len, Style};

/// Renders `rows` as an aligned block, each line prefixed by `indent` spaces.
pub fn render<K: AsRef<str>>(indent: usize, rows: &[(K, String)]) -> String {
    let width = max_key_width(rows);
    render_with_width(indent, width, rows)
}

/// Maximum visible key width across `rows`.
pub fn max_key_width<K: AsRef<str>>(rows: &[(K, String)]) -> usize {
    rows.iter()
        .map(|(key, _)| visible_len(key.as_ref()))
        .max()
        .unwrap_or(0)
}

/// Renders `rows` padded to a caller-supplied `width` (useful for global
/// alignment across multiple sections such as `version`).
pub fn render_with_width<K: AsRef<str>>(
    indent: usize,
    width: usize,
    rows: &[(K, String)],
) -> String {
    let lead = " ".repeat(indent);
    rows.iter()
        .map(|(key, value)| {
            let key_s = key.as_ref();
            if value.is_empty() {
                format!("{lead}{key_s}").trim_end().to_string()
            } else {
                let pad = width.saturating_sub(visible_len(key_s)) + 2;
                let gap = " ".repeat(pad);
                format!("{lead}{key_s}{gap}{value}").trim_end().to_string()
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// A titled block with a styled section header rule and indented aligned rows.
pub fn section<K: AsRef<str>>(
    style: Style,
    title: &str,
    subtitle: Option<&str>,
    rows: &[(K, String)],
) -> String {
    let width = max_key_width(rows);
    section_with_width(style, title, subtitle, width, rows)
}

/// A titled block whose rows align to a shared `width`.
pub fn section_with_width<K: AsRef<str>>(
    style: Style,
    title: &str,
    subtitle: Option<&str>,
    width: usize,
    rows: &[(K, String)],
) -> String {
    let mut out = style.section_header(title, subtitle);
    if !rows.is_empty() {
        out.push('\n');
        out.push_str(&render_with_width(2, width, rows));
    }
    out
}

/// A 2-column table with a styled header row and subtle divider (used by `keys`).
pub fn columns<K: AsRef<str>>(style: Style, headers: (&str, &str), rows: &[(K, String)]) -> String {
    let key_width = rows
        .iter()
        .map(|(k, _)| visible_len(k.as_ref()))
        .chain(std::iter::once(visible_len(headers.0)))
        .max()
        .unwrap_or(0);
    let val_width = rows
        .iter()
        .map(|(_, v)| visible_len(v))
        .chain(std::iter::once(visible_len(headers.1)))
        .max()
        .unwrap_or(0);

    let mut lines = Vec::with_capacity(rows.len() + 2);
    let header_gap = " ".repeat(key_width.saturating_sub(visible_len(headers.0)) + 2);
    lines.push(format!(
        "{}{header_gap}{}",
        style.cyan_bold(headers.0),
        style.cyan_bold(headers.1)
    ));
    let rule_left = "─".repeat(key_width);
    let rule_right = "─".repeat(val_width);
    lines.push(style.dim(&format!("{rule_left}  {rule_right}")));

    for (k, v) in rows {
        let ks = k.as_ref();
        if v.is_empty() {
            lines.push(ks.trim_end().to_string());
        } else {
            let gap = " ".repeat(key_width.saturating_sub(visible_len(ks)) + 2);
            lines.push(format!("{ks}{gap}{v}").trim_end().to_string());
        }
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::style::strip_ansi;

    fn owned<'a>(rows: &[(&'a str, &str)]) -> Vec<(&'a str, String)> {
        rows.iter().map(|(k, v)| (*k, v.to_string())).collect()
    }

    #[test]
    fn pads_to_the_longest_key_with_a_two_space_gap() {
        let out = render(
            2,
            &owned(&[
                ("Present", "true"),
                ("Capacity", "98%"),
                ("Temperature", "21.5 °C"),
            ]),
        );
        assert_eq!(
            out,
            "  Present      true\n  Capacity     98%\n  Temperature  21.5 °C"
        );
    }

    #[test]
    fn ansi_styled_keys_and_values_align_identically_to_plain() {
        let plain_style = Style::plain();
        let color_style = Style::colored();

        let plain = render(
            2,
            &[
                (plain_style.bold("State"), plain_style.badge_ok("parked")),
                (plain_style.bold("Seatbox"), plain_style.badge_ok("locked")),
            ],
        );
        let colored = render(
            2,
            &[
                (color_style.bold("State"), color_style.badge_ok("parked")),
                (color_style.bold("Seatbox"), color_style.badge_ok("locked")),
            ],
        );
        assert!(colored.contains("\x1b["));
        assert_eq!(strip_ansi(&colored), plain);
    }

    #[test]
    fn no_line_ends_in_whitespace_even_with_an_empty_value() {
        let out = render(0, &owned(&[("a", ""), ("longer", "x")]));
        assert_eq!(out, "a\nlonger  x");
        assert!(out.lines().all(|line| line == line.trim_end()));
    }

    #[test]
    fn section_uses_styled_header_and_indented_rows() {
        let plain = section(
            Style::plain(),
            "Battery 0",
            Some("● active"),
            &owned(&[("Present", "true"), ("Power confirmed off", "true")]),
        );
        let colored = section(
            Style::colored(),
            "Battery 0",
            Some(&Style::colored().badge_ok("active")),
            &owned(&[("Present", "true"), ("Power confirmed off", "true")]),
        );
        assert_eq!(strip_ansi(&colored), plain);
        let mut lines = plain.lines();
        assert!(lines.next().unwrap().starts_with("── Battery 0  ● active "));
        assert_eq!(lines.next().unwrap(), "  Present              true");
        assert_eq!(lines.next().unwrap(), "  Power confirmed off  true");
    }

    #[test]
    fn columns_table_aligns_header_and_rows() {
        let plain = columns(
            Style::plain(),
            ("KEY", "OWNER"),
            &[
                ("ble", "bluetooth-service".to_string()),
                ("aux-battery", "battery-service".to_string()),
            ],
        );
        let colored = columns(
            Style::colored(),
            ("KEY", "OWNER"),
            &[
                ("ble", "bluetooth-service".to_string()),
                ("aux-battery", "battery-service".to_string()),
            ],
        );
        assert_eq!(strip_ansi(&colored), plain);
        let lines: Vec<&str> = plain.lines().collect();
        assert_eq!(lines[0], "KEY          OWNER");
        assert_eq!(lines[1], "───────────  ─────────────────");
        assert_eq!(lines[2], "ble          bluetooth-service");
        assert_eq!(lines[3], "aux-battery  battery-service");
    }
}
