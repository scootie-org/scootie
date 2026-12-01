//! Aligned key/value output for the multi-field commands.
//!
//! Every block is laid out against its own longest key: keys are left-aligned,
//! exactly two spaces follow the widest key, and values are never padded, so no
//! line carries trailing whitespace. Blocks are independent — a section with
//! one row reads like a plain pair.

/// Renders `rows` as an aligned block, each line prefixed by `indent` spaces.
pub fn render(indent: usize, rows: &[(&str, String)]) -> String {
    let width = rows
        .iter()
        .map(|(key, _)| key.chars().count())
        .max()
        .unwrap_or(0);
    let lead = " ".repeat(indent);
    rows.iter()
        .map(|(key, value)| {
            let gap = " ".repeat(width - key.chars().count() + 2);
            format!("{lead}{key}{gap}{value}").trim_end().to_string()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// A titled block: `title  subtitle`, then `rows` in a block indented by two
/// spaces. `subtitle` may be empty, leaving just the title.
pub fn section(title: &str, subtitle: &str, rows: &[(&str, String)]) -> String {
    let mut out = render(0, &[(title, subtitle.to_string())]);
    if !rows.is_empty() {
        out.push('\n');
        out.push_str(&render(2, rows));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn owned<'a>(rows: &[(&'a str, &str)]) -> Vec<(&'a str, String)> {
        rows.iter().map(|(k, v)| (*k, v.to_string())).collect()
    }

    #[test]
    fn pads_to_the_longest_key_with_a_two_space_gap() {
        let out = render(
            2,
            &owned(&[
                ("present", "true"),
                ("capacity", "98 %"),
                ("temperature", "21.5 C"),
            ]),
        );
        assert_eq!(
            out,
            "  present      true\n  capacity     98 %\n  temperature  21.5 C"
        );
    }

    #[test]
    fn a_single_row_is_just_key_gap_value() {
        assert_eq!(
            render(2, &owned(&[("status", "unknown")])),
            "  status  unknown"
        );
    }

    #[test]
    fn no_line_ends_in_whitespace_even_with_an_empty_value() {
        let out = render(0, &owned(&[("a", ""), ("longer", "x")]));
        assert_eq!(out, "a\nlonger  x");
        assert!(out.lines().all(|line| line == line.trim_end()));
    }

    #[test]
    fn section_aligns_its_rows_against_their_own_longest_key() {
        assert_eq!(
            section(
                "Battery",
                "0",
                &owned(&[("present", "true"), ("temperature-state", "ok")])
            ),
            "Battery  0\n  present            true\n  temperature-state  ok"
        );
        assert_eq!(section("nRF", "nrf-3", &[]), "nRF  nrf-3");
    }
}
