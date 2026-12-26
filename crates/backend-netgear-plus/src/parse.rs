//! HTML parsers for the EMx web UI pages.
//!
//! Structure knowledge comes from `py-netgear-plus` (`parsers.EMxSeries`,
//! Apache-2.0) and from the GS810EMX firmware 1.7.1.3, whose
//! `interface_stats.html` rows lack the `class="portID"` attribute: rows are
//! therefore recognised by their content (first cell = port number), not by class.

use scraper::{ElementRef, Html, Selector};

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ParseError {
    #[error("login page has no `rand` value")]
    NoRand,
    #[error("login reply has no session token (wrong password or session already open)")]
    NoToken,
    #[error(
        "{page}: expected ports 1..={expected}, found {found:?}; unrecognised rows: {rejected:?}"
    )]
    PortSet {
        page: &'static str,
        expected: u16,
        found: Vec<u16>,
        /// Shape of the table rows that were not recognised as port rows
        /// (cell counts and the start of the first cell only, never counters),
        /// so that a new firmware layout can be diagnosed from the log alone.
        rejected: Vec<String>,
    },
    #[error("{0}: page is the login page (session not valid)")]
    NotLoggedIn(&'static str),
}

fn sel(s: &str) -> Selector {
    // Selectors are compile-time constants of this module; a typo is caught by tests.
    Selector::parse(s).unwrap_or_else(|_| panic!("invalid selector {s}"))
}

fn text(e: &ElementRef<'_>) -> String {
    e.text()
        .collect::<Vec<_>>()
        .join(" ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Text of a whole page, on one line, without its markup.
pub fn page_text(html: &str) -> String {
    text(&Html::parse_document(html).root_element())
}

/// True if the page is (or redirects to) the login page.
///
/// A page with port rows never is, whatever it contains: a port label may hold
/// one of the texts looked for here, and a live session taken for a closed one
/// would be left open on the switch.
pub fn is_login_page(html: &str) -> bool {
    let doc = Html::parse_document(html);
    let looks_like_it = html.contains("/wmi/login")
        || html
            .to_ascii_lowercase()
            .contains("<title>redirect to login</title>")
        || doc.select(&sel("input#rand")).next().is_some();
    looks_like_it && !has_settings_rows(&doc) && !has_stats_rows(&doc)
}

/// True if the page is `port_settings.html`, known by its title or its rows.
/// The GS810EMX answers the port form with it.
pub fn is_port_settings_page(html: &str) -> bool {
    let doc = Html::parse_document(html);
    let titled = doc
        .select(&sel("title"))
        .next()
        .is_some_and(|t| text(&t).eq_ignore_ascii_case("Port Status"));
    titled || has_settings_rows(&doc)
}

fn has_settings_rows(doc: &Html) -> bool {
    let (td, port_no) = (sel("td"), sel(PORT_NO));
    doc.select(&sel("tr"))
        .any(|tr| settings_row(&tr, &td, &port_no).is_some())
}

fn has_stats_rows(doc: &Html) -> bool {
    let (cell, td) = (sel("td, th"), sel("td"));
    doc.select(&sel("tr")).any(|tr| {
        let cells = direct_cells(&tr, &cell);
        cells.len() >= 4
            && cells.iter().any(|c| td.matches(c))
            && leading_port_number(&text(&cells[0])).is_some()
    })
}

/// Login page: `(rand, model from <title>)`.
pub fn login_page(html: &str) -> Result<(String, Option<String>), ParseError> {
    let doc = Html::parse_document(html);
    let rand = doc
        .select(&sel("input#rand"))
        .next()
        .and_then(|e| e.value().attr("value"))
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .ok_or(ParseError::NoRand)?
        .to_string();
    let model = doc
        .select(&sel("title"))
        .next()
        .map(|t| text(&t).replace("NETGEAR", "").trim().to_string())
        .filter(|t| !t.is_empty());
    Ok((rand, model))
}

/// Login reply: the session token in `<input name="Gambit" value="...">`.
pub fn session_token(html: &str) -> Result<String, ParseError> {
    Html::parse_document(html)
        .select(&sel(r#"input[name="Gambit"]"#))
        .filter_map(|e| e.value().attr("value"))
        .map(str::trim)
        .find(|v| !v.is_empty())
        .map(str::to_string)
        .ok_or(ParseError::NoToken)
}

/// One row of `port_settings.html`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PortStatusRow {
    pub port: u16,
    pub description: Option<String>,
    pub up: bool,
    pub speed_mbps: u32,
    pub full_duplex: bool,
    pub settings: PortSettings,
}

/// Current settings of a port, as the page's own form would send them back.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PortSettings {
    /// "Speed" setting: value and text of the `PHYSICAL_MODE` cell.
    pub physical_mode: Option<String>,
    pub physical_mode_text: String,
    /// `FLOW_CONTROL_MODE` value.
    pub flow_control: Option<String>,
    /// Port label, exactly as stored (HTML entities decoded).
    pub label: String,
    /// Why `label` may not be the whole label. Such a label must not be sent
    /// back: the switch would store what we failed to read.
    pub label_doubt: Option<String>,
    /// Everything the port number cell holds: just the number, unless the
    /// firmware shows a label there too.
    pub number_cell: String,
}

/// `PHYSICAL_MODE` of a port left on automatic negotiation.
pub const PHYSICAL_MODE_AUTO: &str = "1";
/// `PHYSICAL_MODE` of a disabled port: the page has no separate on/off control.
pub const PHYSICAL_MODE_DISABLE: &str = "6";

impl PortSettings {
    /// Administrative state. `None` when the value is missing, unknown or not
    /// the one the page's text announces.
    pub fn enabled(&self) -> Option<bool> {
        let text = self.physical_mode_text.as_str();
        match self.physical_mode.as_deref()? {
            PHYSICAL_MODE_AUTO if text.eq_ignore_ascii_case("Auto") => Some(true),
            PHYSICAL_MODE_DISABLE if text.eq_ignore_ascii_case("Disable") => Some(false),
            // Forced speeds: 10M/100M, half/full.
            "2" | "3" | "4" | "5" if !text.eq_ignore_ascii_case("Disable") => Some(true),
            _ => None,
        }
    }

    /// Whether the port is in the exact state a port write asks for: `Auto`
    /// or `Disable`. A forced speed is enabled, but no write asks for it.
    pub fn is_set_to(&self, enabled: bool) -> bool {
        let mode = if enabled {
            PHYSICAL_MODE_AUTO
        } else {
            PHYSICAL_MODE_DISABLE
        };
        self.enabled() == Some(enabled) && self.physical_mode.as_deref() == Some(mode)
    }
}

/// Non-empty values of the form fields of a cell. The session token, which the
/// page repeats in its rows, is left out: it is no label, and must not be
/// logged.
fn field_values(cell: &ElementRef<'_>) -> Vec<String> {
    cell.select(&sel("input, textarea, select"))
        .filter(|f| f.value().attr("name") != Some("Gambit"))
        .map(|f| match f.value().attr("value") {
            Some(v) => v.to_string(),
            None => f.text().collect(),
        })
        .filter(|v| !v.is_empty())
        .collect()
}

/// Content of the number cell of `port`: its text, then its form fields that
/// hold anything but that number (the row's `PORT_NO` does).
fn number_cell(cell: &ElementRef<'_>, port: u16) -> String {
    let mut out = text(cell);
    for value in field_values(cell) {
        if value.trim() != port.to_string() {
            out.push_str(&format!(" [field: {value}]"));
        }
    }
    out
}

/// Port label of a cell: its text, not normalised (inner spaces are part of
/// the label), and why that may not be the whole label. `description` is the
/// same cell as read for display.
fn port_label(cell: &ElementRef<'_>, description: &str) -> (String, Option<String>) {
    let label = cell
        .text()
        .collect::<String>()
        .replace('\u{a0}', " ")
        .trim()
        .to_string();
    let fields = field_values(cell);
    let doubt = if !fields.is_empty() {
        Some(format!("its cell contains a form field: {fields:?}"))
    } else if label != description {
        Some(format!("read as {label:?} and as {description:?}"))
    } else {
        None
    };
    (label, doubt)
}

/// Value of the only input called `name` in the row; `None` if there is none
/// or more than one.
fn single_input(cells: &[ElementRef<'_>], name: &str) -> Option<String> {
    let input = sel("input");
    let mut values = cells
        .iter()
        .flat_map(|c| c.select(&input))
        .filter(|i| i.value().attr("name") == Some(name))
        .filter_map(|i| i.value().attr("value"));
    let first = values.next()?.trim().to_string();
    (values.next().is_none() && !first.is_empty()).then_some(first)
}

/// Parse a "Linked Speed" cell: `10G Full`, `2.5G Full`, `1000M Full`, `100M Half`, `No Speed`...
pub fn parse_speed(cell: &str) -> (u32, bool) {
    let up = cell.to_ascii_uppercase();
    let full = !up.contains("HALF");
    let token = up
        .replace("FULL", "")
        .replace("HALF", "")
        .trim()
        .to_string();
    let mbps = match token.as_str() {
        "10G" | "10000M" => 10_000,
        "5G" | "5000M" => 5_000,
        "2.5G" | "2500M" => 2_500,
        "1G" | "1000M" => 1_000,
        "100M" => 100,
        "10M" => 10,
        _ => 0,
    };
    (mbps, full)
}

const PORT_NO: &str = r#"input[name="PORT_NO"]"#;

/// Port and cells of a row of `port_settings.html`; `None` for any other row.
fn settings_row<'a>(
    tr: &ElementRef<'a>,
    td: &Selector,
    port_no: &Selector,
) -> Option<(u16, Vec<ElementRef<'a>>)> {
    // Direct cells only: outer layout rows contain the whole nested table.
    let cells = direct_cells(tr, td);
    if cells.len() < 6 {
        return None;
    }
    let port = cells[1]
        .select(port_no)
        .filter_map(|i| i.value().attr("value"))
        .find_map(|v| v.trim().parse::<u16>().ok())?;
    Some((port, cells))
}

/// `port_settings.html`: rows that contain a hidden `PORT_NO` input.
/// Cells: checkbox, port, description, status, speed mode, linked speed, flow control, MTU.
pub fn port_settings(html: &str, ports: u16) -> Result<Vec<PortStatusRow>, ParseError> {
    if is_login_page(html) {
        return Err(ParseError::NotLoggedIn("port_settings"));
    }
    let doc = Html::parse_document(html);
    let td = sel("td");
    let port_no = sel(PORT_NO);
    let desc_input = sel("input");
    let mut rows = Vec::new();
    for tr in doc.select(&sel("tr")) {
        let Some((port, cells)) = settings_row(&tr, &td, &port_no) else {
            continue;
        };
        let description = {
            let t = text(&cells[2]);
            let t = if t.is_empty() {
                cells[2]
                    .select(&desc_input)
                    .filter_map(|i| i.value().attr("value"))
                    .map(|v| v.trim().to_string())
                    .next()
                    .unwrap_or_default()
            } else {
                t
            };
            Some(t).filter(|t| !t.is_empty())
        };
        let (label, label_doubt) =
            port_label(&cells[2], description.as_deref().unwrap_or_default());
        let status = text(&cells[3]);
        let up = matches!(
            status.to_ascii_uppercase().as_str(),
            "UP" | "CONNECTED" | "AKTIV"
        );
        let (speed, full) = parse_speed(&text(&cells[5]));
        rows.push(PortStatusRow {
            port,
            description,
            up,
            speed_mbps: if up { speed } else { 0 },
            full_duplex: up && full,
            settings: PortSettings {
                physical_mode: single_input(&cells, "PHYSICAL_MODE"),
                physical_mode_text: text(&cells[4]),
                flow_control: single_input(&cells, "FLOW_CONTROL_MODE"),
                label,
                label_doubt,
                number_cell: number_cell(&cells[1], port),
            },
        });
    }
    check_ports(
        "port_settings",
        rows.iter().map(|r| r.port).collect(),
        ports,
        Vec::new(),
    )?;
    rows.sort_by_key(|r| r.port);
    Ok(rows)
}

/// One row of `interface_stats.html`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PortCounters {
    pub port: u16,
    pub rx_bytes: u64,
    pub tx_bytes: u64,
    pub crc_errors: u64,
}

/// `interface_stats.html`: data rows whose first cell **starts with** the port
/// number, followed by bytes received, bytes sent, CRC error packets.
///
/// Row recognition mirrors the parser proven on GS810EMX firmware 1.7.1.3:
/// every `tr` with at least one `td`, direct `td`/`th` cells, at least 4 cells,
/// first cell beginning with a number (e.g. `1 Uplink`). A first real read on
/// that firmware lost ports 1, 9 and 10 with a stricter rule (exact number,
/// `td` only). Non-numeric counter cells read as 0.
pub fn interface_stats(html: &str, ports: u16) -> Result<Vec<PortCounters>, ParseError> {
    if is_login_page(html) {
        return Err(ParseError::NotLoggedIn("interface_stats"));
    }
    let doc = Html::parse_document(html);
    let cell = sel("td, th");
    let td = sel("td");
    let mut rows: Vec<PortCounters> = Vec::new();
    let mut rejected: Vec<String> = Vec::new();
    for tr in doc.select(&sel("tr")) {
        // Only direct cells: nested layout tables must not be flattened.
        let elems = direct_cells(&tr, &cell);
        if !elems.iter().any(|c| td.matches(c)) {
            continue;
        }
        let cells: Vec<String> = elems.iter().map(text).collect();
        let port = leading_port_number(&cells[0]);
        let Some(port) = port.filter(|_| cells.len() >= 4) else {
            if cells.len() >= 4 || port.is_some() {
                rejected.push(row_shape(&elems, &cells));
            }
            continue;
        };
        let num = |s: &str| s.replace(',', "").trim().parse::<u64>().unwrap_or(0);
        if rows.iter().any(|r| r.port == port) {
            continue;
        }
        rows.push(PortCounters {
            port,
            rx_bytes: num(&cells[1]),
            tx_bytes: num(&cells[2]),
            crc_errors: num(&cells[3]),
        });
    }
    check_ports(
        "interface_stats",
        rows.iter().map(|r| r.port).collect(),
        ports,
        rejected,
    )?;
    rows.sort_by_key(|r| r.port);
    Ok(rows)
}

fn direct_cells<'a>(tr: &ElementRef<'a>, td: &Selector) -> Vec<ElementRef<'a>> {
    tr.children()
        .filter_map(ElementRef::wrap)
        .filter(|c| td.matches(c))
        .collect()
}

/// Port number at the start of a cell: `1`, `1 Uplink`, `9 (Media Streaming)`.
/// A number directly followed by `.` or `,` (`2.5G`, `1,234`) is not a port.
fn leading_port_number(cell: &str) -> Option<u16> {
    let t = cell.trim_start();
    let end = t.find(|c: char| !c.is_ascii_digit()).unwrap_or(t.len());
    if end == 0 || matches!(t[end..].chars().next(), Some('.' | ',')) {
        return None;
    }
    t[..end].parse().ok()
}

/// Layout summary of an unrecognised row, for diagnostics: number of cells,
/// number of `th`, and the first 24 characters of the first cell (a port label
/// at most; counters are never included).
fn row_shape(elems: &[ElementRef<'_>], cells: &[String]) -> String {
    let th = elems.iter().filter(|e| e.value().name() == "th").count();
    let first: String = cells
        .first()
        .map(|c| c.chars().take(24).collect())
        .unwrap_or_default();
    format!("cells={} th={th} first={first:?}", cells.len())
}

fn check_ports(
    page: &'static str,
    mut found: Vec<u16>,
    expected: u16,
    mut rejected: Vec<String>,
) -> Result<(), ParseError> {
    found.sort_unstable();
    if found != (1..=expected).collect::<Vec<_>>() {
        rejected.truncate(12);
        return Err(ParseError::PortSet {
            page,
            expected,
            found,
            rejected,
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const FX: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/fixtures/gs810emx");

    fn fixture(name: &str) -> String {
        std::fs::read_to_string(format!("{FX}/{name}")).unwrap()
    }

    #[test]
    fn login_page_rand_and_model() {
        let (rand, model) = login_page(&fixture("login.html")).unwrap();
        assert_eq!(rand, "1234567890");
        assert_eq!(model.as_deref(), Some("GS810EMX"));
        assert!(is_login_page(&fixture("login.html")));
        assert_eq!(login_page("<html></html>").unwrap_err(), ParseError::NoRand);
    }

    #[test]
    fn token_from_login_reply() {
        assert_eq!(
            session_token(&fixture("homepage.html")).unwrap(),
            "fixturetokenaaaaaaaaaaaaaaaaaaaaaaa"
        );
        assert_eq!(
            session_token(&fixture("login.html")).unwrap_err(),
            ParseError::NoToken
        );
    }

    #[test]
    fn port_settings_fixture() {
        let rows = port_settings(&fixture("port_settings.html"), 10).unwrap();
        assert_eq!(rows.len(), 10);
        assert_eq!(
            rows[0],
            PortStatusRow {
                port: 1,
                description: Some("uplink".into()),
                up: true,
                speed_mbps: 10_000,
                full_duplex: true,
                settings: PortSettings {
                    physical_mode: Some("1".into()),
                    physical_mode_text: "Auto".into(),
                    flow_control: Some("1".into()),
                    label: "uplink".into(),
                    label_doubt: None,
                    number_cell: "1".into(),
                },
            }
        );
        assert_eq!(rows[1].speed_mbps, 100);
        assert_eq!(rows[2].speed_mbps, 1_000);
        assert!(!rows[3].up && rows[3].speed_mbps == 0);
        assert!(rows[4..].iter().all(|r| !r.up));
    }

    #[test]
    fn administrative_state_needs_a_known_and_consistent_value() {
        let s = |mode: Option<&str>, text: &str| PortSettings {
            physical_mode: mode.map(Into::into),
            physical_mode_text: text.into(),
            ..Default::default()
        };
        assert_eq!(s(Some("1"), "Auto").enabled(), Some(true));
        assert_eq!(s(Some("6"), "Disable").enabled(), Some(false));
        assert_eq!(s(Some("5"), "100M Full").enabled(), Some(true));
        assert_eq!(s(Some("6"), "Auto").enabled(), None);
        assert_eq!(s(Some("1"), "Disable").enabled(), None);
        assert_eq!(s(Some("9"), "Auto").enabled(), None);
        assert_eq!(s(None, "Disable").enabled(), None);
        // The states a write can ask for: a forced speed is not one of them.
        assert!(s(Some("1"), "Auto").is_set_to(true));
        assert!(s(Some("6"), "Disable").is_set_to(false));
        assert!(!s(Some("5"), "100M Full").is_set_to(true));
        assert!(!s(Some("1"), "Auto").is_set_to(false));
        assert!(!s(Some("1"), "Disable").is_set_to(true));
        assert!(!s(None, "Auto").is_set_to(true));
    }

    #[test]
    fn labels_are_kept_as_stored() {
        let html = fixture("port_settings.html").replace(
            "sel=\"input\">uplink<",
            "sel=\"input\">Main  up&#40;A&#41;&nbsp;1<",
        );
        let rows = port_settings(&html, 10).unwrap();
        assert_eq!(rows[0].settings.label, "Main  up(A) 1");
    }

    #[test]
    fn a_label_that_may_be_incomplete_is_reported() {
        let cell = |content: &str| {
            let html = fixture("port_settings.html").replace(
                "sel=\"input\">uplink<",
                &format!("sel=\"input\">{content}<"),
            );
            port_settings(&html, 10).unwrap()[0].settings.clone()
        };
        for content in [
            // Held in a form field, alone or next to a text.
            "<input type=\"text\" value=\"Media Streaming\">",
            "uplink<input type=\"hidden\" value=\"Media Streaming\">",
            "uplink<input type=\"text\" value=\"uplink\">",
            "<input value=\"\"><input value=\"Media Streaming\">",
            "<textarea>uplink</textarea>",
            "<select><option value=\"1\">uplink</option></select>",
            // Two readings that differ.
            "Media<br>Streaming",
            "Main  uplink",
        ] {
            assert!(cell(content).label_doubt.is_some(), "{content}");
        }
        for (content, label) in [
            ("", ""),
            ("&nbsp;", ""),
            ("Media Streaming", "Media Streaming"),
            ("Media&nbsp;Streaming", "Media Streaming"),
            ("Desk &#38; lamp &#40;A&#41;", "Desk & lamp (A)"),
            ("uplink<input type=\"text\" value=\"\">", "uplink"),
        ] {
            let s = cell(content);
            assert_eq!(
                (s.label.as_str(), s.label_doubt),
                (label, None),
                "{content}"
            );
        }
    }

    #[test]
    fn interface_stats_fixture_without_portid_class() {
        let rows = interface_stats(&fixture("interface_stats.html"), 10).unwrap();
        assert_eq!(rows.len(), 10);
        assert_eq!(
            rows[0],
            PortCounters {
                port: 1,
                rx_bytes: 912_345_678_901,
                tx_bytes: 98_765_432_109,
                crc_errors: 0
            }
        );
        assert_eq!(rows[2].crc_errors, 3);
        assert_eq!(rows[9].rx_bytes, 0);
    }

    #[test]
    fn interface_stats_with_portid_class_upstream_layout() {
        // Same table but with class="portID" rows, as on GS110EMX firmwares.
        let html = fixture("interface_stats.html").replace(
            "<tr>\n          <td class=\"def firstCol\"",
            "<tr class=\"portID\">\n          <td class=\"def firstCol\"",
        );
        assert_eq!(interface_stats(&html, 10).unwrap().len(), 10);
    }

    /// Regression: first real read on GS810EMX 1.7.1.3 failed with
    /// "expected ports 1..=10, found [2, 3, 4, 5, 6, 7, 8]". Rows have no
    /// `class="portID"`, no `</tr>`, and the first cell of ports 1, 9 and 10
    /// carries more than the bare number (label, `<br>`, `th`, `&nbsp;`).
    #[test]
    fn interface_stats_labelled_first_cells_regression() {
        let html = fixture("interface_stats_labelled.html");
        assert!(!html.contains("portID"));
        let rows = interface_stats(&html, 10).unwrap();
        assert_eq!(
            rows.iter().map(|r| r.port).collect::<Vec<_>>(),
            (1..=10).collect::<Vec<_>>()
        );
        assert_eq!(rows[0].rx_bytes, 912_345_678_901);
        assert_eq!(rows[0].tx_bytes, 98_765_432_109);
        assert_eq!(rows[2].crc_errors, 3);
        // `9<br>Media Streaming`; non-numeric CRC cell reads as 0.
        assert_eq!(
            rows[8],
            PortCounters {
                port: 9,
                rx_bytes: 7777,
                tx_bytes: 8888,
                crc_errors: 0
            }
        );
        // `<th>10&nbsp;(Gaming)</th>`, thousands separator in a counter.
        assert_eq!(
            rows[9],
            PortCounters {
                port: 10,
                rx_bytes: 1000,
                tx_bytes: 2000,
                crc_errors: 1
            }
        );
    }

    #[test]
    fn unrecognised_rows_are_described_in_the_error() {
        // Break port 9 the way an unknown firmware could: label before the number.
        let html = fixture("interface_stats_labelled.html")
            .replace("9<br>Media Streaming", "Media Streaming 9");
        let err = interface_stats(&html, 10).unwrap_err();
        let ParseError::PortSet {
            found, rejected, ..
        } = &err
        else {
            panic!("unexpected error {err:?}");
        };
        assert!(!found.contains(&9));
        // The header row and the broken row, nothing else.
        assert_eq!(
            rejected,
            &[
                r#"cells=4 th=0 first="Port""#,
                r#"cells=4 th=0 first="Media Streaming 9""#
            ]
        );
        // Counters never appear in the diagnostic.
        assert!(!err.to_string().contains("7777"));
    }

    #[test]
    fn leading_port_numbers() {
        assert_eq!(leading_port_number("1"), Some(1));
        assert_eq!(leading_port_number(" 10 (Gaming)"), Some(10));
        assert_eq!(leading_port_number("9 Media Streaming"), Some(9));
        assert_eq!(leading_port_number("1*"), Some(1));
        assert_eq!(leading_port_number("2.5G"), None);
        assert_eq!(leading_port_number("1,234"), None);
        assert_eq!(leading_port_number("Port"), None);
        assert_eq!(leading_port_number(""), None);
        assert_eq!(leading_port_number("99999999"), None);
    }

    #[test]
    fn port_settings_labelled_port_cells() {
        // Same firmware quirk applied to port_settings: label text in the port
        // cell, no class="portID", no </tr>. Ports come from PORT_NO.
        let html = fixture("port_settings.html")
            .replace("<tr class=\"portID\">", "<tr>")
            .replace("</tr>\n              <tr>", "\n              <tr>")
            .replace("sel=\"text\">9\n", "sel=\"text\">9<br>Media Streaming\n")
            .replace("sel=\"text\">10\n", "sel=\"text\">10&nbsp;(Gaming)\n")
            .replace("sel=\"text\">1\n", "sel=\"text\">1 <span>uplink</span>\n");
        assert!(html.contains("Media Streaming") && html.contains("(Gaming)"));
        assert!(!html.contains("portID"));
        let rows = port_settings(&html, 10).unwrap();
        assert_eq!(
            rows.iter().map(|r| r.port).collect::<Vec<_>>(),
            (1..=10).collect::<Vec<_>>()
        );
        assert_eq!(rows[0].speed_mbps, 10_000);
        assert!(rows[8..].iter().all(|r| !r.up));
        let cells: Vec<_> = rows.iter().map(|r| &r.settings.number_cell[..]).collect();
        assert_eq!(cells[..3], ["1 uplink", "2", "3"]);
        assert_eq!(cells[7..], ["8", "9 Media Streaming", "10 (Gaming)"]);
    }

    #[test]
    fn the_number_cell_reports_everything_but_the_row_s_own_fields() {
        let cell = |extra: &str| {
            let html = fixture("port_settings.html").replace(
                "name=\"PORT_NO\" value=\"5\" >",
                &format!("name=\"PORT_NO\" value=\"5\" >{extra}"),
            );
            port_settings(&html, 10).unwrap()[4]
                .settings
                .number_cell
                .clone()
        };
        for clean in [
            "",
            "&nbsp;",
            "<input name=\"x\" value=\"\">",
            // The session token: neither a label nor something to log.
            "<input type=\"hidden\" name=\"Gambit\" value=\"tok\">",
        ] {
            assert_eq!(cell(clean), "5", "{clean}");
        }
        for (extra, expected) in [
            ("Gaming", "5 Gaming"),
            ("<input value=\"Gaming\">", "5 [field: Gaming]"),
            ("<input name=\"PORT_NO\" value=\"6\">", "5 [field: 6]"),
        ] {
            assert_eq!(cell(extra), expected);
        }
    }

    #[test]
    fn missing_port_is_an_error() {
        let html = fixture("interface_stats.html").replace(">10</td>", ">11</td>");
        assert!(matches!(
            interface_stats(&html, 10),
            Err(ParseError::PortSet { .. })
        ));
    }

    #[test]
    fn login_page_instead_of_data_is_detected() {
        assert_eq!(
            port_settings(&fixture("logout.html"), 10).unwrap_err(),
            ParseError::NotLoggedIn("port_settings")
        );
        assert!(is_login_page(&fixture("logout.html")));
    }

    #[test]
    fn a_page_with_port_rows_is_never_the_login_page() {
        let settings = fixture("port_settings.html")
            .replace("sel=\"input\">uplink<", "sel=\"input\">/wmi/login<");
        let stats =
            fixture("interface_stats_labelled.html").replace("Media Streaming", "/wmi/login");
        for page in [&settings, &stats] {
            assert!(page.contains("/wmi/login"));
            assert!(!is_login_page(page));
        }
        assert_eq!(
            port_settings(&settings, 10).unwrap()[0].settings.label,
            "/wmi/login"
        );
        assert!(interface_stats(&stats, 10).is_ok());
        // The same texts without any port row.
        assert!(is_login_page("<table><tr><td>/wmi/login</td></tr></table>"));
    }

    #[test]
    fn the_port_settings_page_is_known_by_its_title_or_its_rows() {
        let page = fixture("port_settings.html");
        assert!(is_port_settings_page(&page));
        assert!(is_port_settings_page(
            &page.replace("Port Status</title>", "</title>")
        ));
        assert!(is_port_settings_page(
            "<html><head>\n<title>Port Status</title></head></html>"
        ));
        for other in [
            "login.html",
            "logout.html",
            "homepage.html",
            "interface_stats.html",
        ] {
            assert!(!is_port_settings_page(&fixture(other)), "{other}");
        }
        assert!(!is_port_settings_page("SUCCESS"));
    }

    #[test]
    fn speeds() {
        assert_eq!(parse_speed("10G Full"), (10_000, true));
        assert_eq!(parse_speed("2.5G Full"), (2_500, true));
        assert_eq!(parse_speed("1000M Full"), (1_000, true));
        assert_eq!(parse_speed("100M Half"), (100, false));
        assert_eq!(parse_speed("No Speed").0, 0);
    }
}
