use pace_cli::{OutputFormat, encode_toon_scalar, render_status};
use pace_core::{
    DashboardSnapshot, NonEmptyLabel, ProviderId, ProviderSnapshot, ProviderState, QuotaModel,
    Ratio, RefreshAttempt, RefreshAttemptKind, ResetTokensSummary, SourceHealth, UsdAmount,
    WindowDuration, WindowKind, build_dashboard, pacing::make_quota_window,
};
use std::collections::BTreeMap;
use std::error::Error;
use std::path::PathBuf;
use std::process::Command;

const PROVIDER_COLUMNS: [&str; 10] = [
    "id",
    "status",
    "health",
    "plan",
    "account",
    "account_active",
    "attempt",
    "resets_avail",
    "note",
    "quota_model",
];

const WINDOW_COLUMNS: [&str; 13] = [
    "provider",
    "account",
    "kind",
    "pool",
    "window_secs",
    "used_pct",
    "resets_in",
    "resets_at",
    "pace",
    "observed_at",
    "cost_usd",
    "budget_usd",
    "is_local_budget",
];

#[derive(Debug, Clone, PartialEq, Eq)]
enum ToonVal {
    Null,
    Bool(bool),
    Int(i64),
    Decimal(String),
    Str(String),
}

#[derive(Debug)]
struct ParsedTable {
    columns: Vec<String>,
    rows: Vec<Vec<ToonVal>>,
}

#[derive(Debug)]
struct ParsedToonDoc {
    scalars: BTreeMap<String, ToonVal>,
    bottleneck: Option<BTreeMap<String, ToonVal>>,
    tables: BTreeMap<String, ParsedTable>,
}

const fn is_disallowed_control(ch: char) -> bool {
    matches!(ch, '\u{2028}' | '\u{2029}') || ch.is_control()
}

fn is_canonical_uint(raw: &str) -> bool {
    raw == "0"
        || (raw
            .as_bytes()
            .first()
            .is_some_and(|b| matches!(b, b'1'..=b'9'))
            && raw.bytes().all(|b| b.is_ascii_digit()))
}

fn is_canonical_udecimal(raw: &str) -> bool {
    let Some((int_part, frac_part)) = raw.split_once('.') else {
        return false;
    };
    is_canonical_uint(int_part)
        && !frac_part.is_empty()
        && frac_part.bytes().all(|b| b.is_ascii_digit())
        && !frac_part.ends_with('0')
}

fn is_ascii_numeric_literal(value: &str) -> bool {
    let bytes = value.as_bytes();
    let mut i = usize::from(matches!(bytes.first(), Some(b'-' | b'+')));
    let int_start = i;
    while bytes.get(i).is_some_and(u8::is_ascii_digit) {
        i += 1;
    }
    if i == int_start {
        return false;
    }
    if bytes.get(i) == Some(&b'.') {
        i += 1;
        let frac_start = i;
        while bytes.get(i).is_some_and(u8::is_ascii_digit) {
            i += 1;
        }
        if i == frac_start {
            return false;
        }
    }
    if matches!(bytes.get(i), Some(b'e' | b'E')) {
        i += 1;
        if matches!(bytes.get(i), Some(b'+' | b'-')) {
            i += 1;
        }
        let exp_start = i;
        while bytes.get(i).is_some_and(u8::is_ascii_digit) {
            i += 1;
        }
        if i == exp_start {
            return false;
        }
    }
    i == bytes.len()
}

fn parse_quoted_toon_scalar(raw: &str) -> Result<ToonVal, String> {
    if raw.len() < 2 || !raw.ends_with('"') {
        return Err(format!("unclosed quoted scalar: {raw:?}"));
    }
    let inner = &raw[1..raw.len() - 1];
    let mut out = String::with_capacity(inner.len());
    let mut chars = inner.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            match chars.next() {
                Some('\\') => out.push('\\'),
                Some('"') => out.push('"'),
                Some('n') => out.push('\n'),
                Some('r') => out.push('\r'),
                Some('t') => out.push('\t'),
                other => return Err(format!("invalid TOON escape: \\{other:?}")),
            }
        } else if ch == '"' {
            return Err(format!("unescaped quote inside quoted scalar: {raw:?}"));
        } else if is_disallowed_control(ch) {
            return Err(format!("raw control char in quoted scalar: {raw:?}"));
        } else {
            out.push(ch);
        }
    }
    Ok(ToonVal::Str(out))
}

fn parse_toon_scalar(raw: &str) -> Result<ToonVal, String> {
    if raw.starts_with('"') {
        return parse_quoted_toon_scalar(raw);
    }
    if raw.is_empty() {
        return Err("empty unquoted scalar".to_owned());
    }
    if raw.trim() != raw {
        return Err(format!(
            "unquoted scalar has surrounding whitespace: {raw:?}"
        ));
    }
    if raw == "null" {
        return Ok(ToonVal::Null);
    }
    if raw == "true" {
        return Ok(ToonVal::Bool(true));
    }
    if raw == "false" {
        return Ok(ToonVal::Bool(false));
    }
    if is_canonical_uint(raw) {
        return raw
            .parse::<i64>()
            .map(ToonVal::Int)
            .map_err(|e| format!("integer overflow in TOON scalar {raw:?}: {e}"));
    }
    if is_canonical_udecimal(raw) {
        return Ok(ToonVal::Decimal(raw.to_owned()));
    }
    if raw.starts_with('-') || raw.starts_with('#') {
        return Err(format!(
            "unquoted scalar starts with reserved char: {raw:?}"
        ));
    }
    if raw.parse::<f64>().is_ok_and(f64::is_finite) || is_ascii_numeric_literal(raw) {
        return Err(format!("unquoted numeric-lookalike scalar: {raw:?}"));
    }
    if raw.chars().any(|ch| {
        matches!(ch, ',' | ':' | '"' | '\\' | '[' | ']' | '{' | '}') || is_disallowed_control(ch)
    }) {
        return Err(format!(
            "unquoted scalar contains structural or control char: {raw:?}"
        ));
    }
    Ok(ToonVal::Str(raw.to_owned()))
}

fn split_toon_row(row: &str) -> Result<Vec<ToonVal>, String> {
    let mut cells = Vec::new();
    let mut current = String::new();
    let mut in_quotes = false;
    let mut escaped = false;

    for ch in row.chars() {
        if in_quotes {
            current.push(ch);
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_quotes = false;
            }
        } else if ch == ',' {
            cells.push(parse_toon_scalar(&current)?);
            current.clear();
        } else if ch == '"' {
            if !current.is_empty() {
                return Err(format!("unexpected quote in unquoted cell: {row:?}"));
            }
            in_quotes = true;
            current.push(ch);
        } else {
            current.push(ch);
        }
    }
    if in_quotes {
        return Err(format!("unclosed quote in tabular row: {row:?}"));
    }
    cells.push(parse_toon_scalar(&current)?);
    Ok(cells)
}

fn parse_table_header(line: &str) -> Result<Option<(String, usize, Vec<String>)>, String> {
    let Some(body) = line.strip_suffix(':') else {
        return Ok(None);
    };
    let Some(bracket_open) = body.find('[') else {
        return Ok(None);
    };
    let name = body[..bracket_open].to_owned();
    if name.is_empty() || name.trim() != name {
        return Err(format!("invalid table name in {line:?}"));
    }
    let rest = &body[bracket_open + 1..];
    let Some((count_str, after_bracket)) = rest.split_once("]{") else {
        return Err(format!("malformed table header: {line:?}"));
    };
    let Some(cols_str) = after_bracket.strip_suffix('}') else {
        return Err(format!("missing closing brace in table header: {line:?}"));
    };
    if !is_canonical_uint(count_str) {
        return Err(format!("invalid row count in {line:?}: {count_str:?}"));
    }
    let expected_rows: usize = count_str
        .parse()
        .map_err(|e| format!("invalid row count in {line:?}: {e}"))?;
    if cols_str.is_empty() {
        return Err(format!("empty column list in table header: {line:?}"));
    }
    let columns: Vec<String> = cols_str.split(',').map(str::to_owned).collect();
    if columns.iter().any(|c| c.is_empty() || c.trim() != c) {
        return Err(format!("invalid column name in table header: {line:?}"));
    }
    Ok(Some((name, expected_rows, columns)))
}

fn parse_bottleneck_block(
    lines: &[&str],
    idx: &mut usize,
) -> Result<BTreeMap<String, ToonVal>, String> {
    let mut obj = BTreeMap::new();
    while let Some(next) = lines.get(*idx).and_then(|l| l.strip_prefix("  ")) {
        if next.starts_with(' ') || next.starts_with('\t') {
            return Err(format!("over-indented bottleneck line: {:?}", lines[*idx]));
        }
        let Some((k, v)) = next.split_once(": ") else {
            return Err(format!("invalid bottleneck field: {next:?}"));
        };
        if k.is_empty() || k.trim() != k {
            return Err(format!("invalid bottleneck key: {k:?}"));
        }
        if obj.insert(k.to_owned(), parse_toon_scalar(v)?).is_some() {
            return Err(format!("duplicate bottleneck key: {k:?}"));
        }
        *idx += 1;
    }
    if obj.is_empty() {
        return Err("empty bottleneck object".to_owned());
    }
    Ok(obj)
}

fn parse_table_rows(
    name: &str,
    expected_rows: usize,
    columns: &[String],
    lines: &[&str],
    idx: &mut usize,
) -> Result<Vec<Vec<ToonVal>>, String> {
    let mut rows = Vec::new();
    while let Some(next) = lines.get(*idx).and_then(|l| l.strip_prefix("  ")) {
        if next.starts_with(' ') || next.starts_with('\t') {
            return Err(format!(
                "over-indented table row in {name}: {:?}",
                lines[*idx]
            ));
        }
        let cells = split_toon_row(next)?;
        if cells.len() != columns.len() {
            return Err(format!(
                "table {name} row had {} cells, expected {}: {next:?}",
                cells.len(),
                columns.len()
            ));
        }
        rows.push(cells);
        *idx += 1;
    }
    if rows.len() != expected_rows {
        return Err(format!(
            "table {name} declared [{expected_rows}] rows, found {}",
            rows.len()
        ));
    }
    Ok(rows)
}

fn parse_toon_doc(doc: &str) -> Result<ParsedToonDoc, String> {
    if doc.contains('\r') {
        return Err("TOON document must not contain CR (\\r)".to_owned());
    }
    let lines: Vec<&str> = doc.lines().collect();
    let mut scalars = BTreeMap::new();
    let mut bottleneck: Option<BTreeMap<String, ToonVal>> = None;
    let mut saw_bottleneck = false;
    let mut tables = BTreeMap::new();
    let mut idx = 0_usize;

    while idx < lines.len() {
        let line = lines[idx];
        if line.starts_with(' ') || line.starts_with('\t') {
            return Err(format!("unexpected indentation at top level: {line:?}"));
        }
        if line == "bottleneck:" {
            if saw_bottleneck {
                return Err("duplicate bottleneck key".to_owned());
            }
            saw_bottleneck = true;
            idx += 1;
            bottleneck = Some(parse_bottleneck_block(&lines, &mut idx)?);
            continue;
        }
        if let Some((name, expected_rows, columns)) = parse_table_header(line)? {
            if tables.contains_key(&name) || scalars.contains_key(&name) || name == "bottleneck" {
                return Err(format!("duplicate table or key: {name:?}"));
            }
            idx += 1;
            let rows = parse_table_rows(&name, expected_rows, &columns, &lines, &mut idx)?;
            tables.insert(name, ParsedTable { columns, rows });
            continue;
        }
        let Some((k, v)) = line.split_once(": ") else {
            return Err(format!("invalid top-level TOON line: {line:?}"));
        };
        if k.is_empty() || k.trim() != k {
            return Err(format!("invalid top-level key: {k:?}"));
        }
        if k == "bottleneck" {
            if saw_bottleneck {
                return Err("duplicate bottleneck key".to_owned());
            }
            if v != "null" {
                return Err(format!("invalid scalar bottleneck value: {v:?}"));
            }
            saw_bottleneck = true;
            bottleneck = None;
        } else {
            if tables.contains_key(k) {
                return Err(format!("duplicate key colliding with table: {k:?}"));
            }
            if scalars
                .insert(k.to_owned(), parse_toon_scalar(v)?)
                .is_some()
            {
                return Err(format!("duplicate top-level key: {k:?}"));
            }
        }
        idx += 1;
    }

    Ok(ParsedToonDoc {
        scalars,
        bottleneck,
        tables,
    })
}

fn full_active_fixture_dir() -> String {
    let mut pb = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    pb.pop();
    pb.push("providers");
    pb.push("tests");
    pb.push("fixtures");
    pb.push("full_active");
    pb.to_string_lossy().into_owned()
}

fn run_pace(args: &[&str]) -> Result<String, Box<dyn Error>> {
    let bin = env!("CARGO_BIN_EXE_pace");
    let output = Command::new(bin).args(args).output()?;
    assert!(
        output.status.success(),
        "pace {:?} failed: {}",
        args,
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(String::from_utf8(output.stdout)?)
}

fn build_active_edge_providers(now: u64) -> Result<Vec<ProviderSnapshot>, Box<dyn Error>> {
    let win_a = make_quota_window(
        WindowKind::Rolling5h,
        Some(NonEmptyLabel::new("Claude & GPT")?),
        Ratio::new(0.55)?,
        Some(Ratio::new(0.50)?),
        WindowDuration::ROLLING_5H,
        Some(now - 60),
        None,
        None,
    )
    .with_resets_at(Some(now + 9_000));
    let win_b = make_quota_window(
        WindowKind::Weekly7d,
        Some(NonEmptyLabel::new("42")?),
        Ratio::new(0.30)?,
        None,
        WindowDuration::WEEKLY_7D,
        None,
        None,
        None,
    );
    let win_c = make_quota_window(
        WindowKind::Monthly,
        Some(NonEmptyLabel::new("-pool:x,y")?),
        Ratio::ONE,
        None,
        WindowDuration::MONTHLY_30D,
        Some(now),
        None,
        None,
    );

    Ok(vec![
        ProviderSnapshot {
            id: ProviderId::ClaudePro,
            display_name: NonEmptyLabel::new("Claude Pro")?,
            short_code: NonEmptyLabel::new("Claude")?,
            account_label: Some(NonEmptyLabel::new("null")?),
            account_active: None,
            source_health: SourceHealth::SnapshotCache,
            detected_path: None,
            state: ProviderState::Active {
                plan_label: NonEmptyLabel::new("Pro, Max")?,
                windows: vec![win_a, win_b],
                sparkline: vec![55],
                allowance_history: Vec::new(),
                top_attribution: None,
            },
            last_attempt: Some(RefreshAttempt {
                kind: RefreshAttemptKind::Stale,
                attempted_at_unix_secs: now,
                detail: Some(NonEmptyLabel::new("cached: 45m, \"stale\"\nretry")?),
                retry_after_unix_secs: None,
            }),
            reset_tokens: Some(ResetTokensSummary {
                available_count: 3,
                usable_now: true,
                requires_limit: false,
                earliest_expires_at_unix_secs: Some(now + 3_600),
                scope_label: None,
                redeem_hint: None,
            }),
            quota_model: None,
            credit_balances: Vec::new(),
        },
        ProviderSnapshot {
            id: ProviderId::ChatGptPlus,
            display_name: NonEmptyLabel::new("ChatGPT Plus")?,
            short_code: NonEmptyLabel::new("Codex")?,
            account_label: Some(NonEmptyLabel::new("team:ops")?),
            account_active: None,
            source_health: SourceHealth::WebSession,
            detected_path: None,
            state: ProviderState::Active {
                plan_label: NonEmptyLabel::new("Plus")?,
                windows: vec![win_c],
                sparkline: vec![100],
                allowance_history: Vec::new(),
                top_attribution: None,
            },
            last_attempt: Some(RefreshAttempt {
                kind: RefreshAttemptKind::Ok,
                attempted_at_unix_secs: now,
                detail: Some(NonEmptyLabel::new("ignored on ok")?),
                retry_after_unix_secs: None,
            }),
            reset_tokens: Some(ResetTokensSummary {
                available_count: 2,
                usable_now: true,
                requires_limit: false,
                earliest_expires_at_unix_secs: Some(now),
                scope_label: None,
                redeem_hint: None,
            }),
            quota_model: None,
            credit_balances: Vec::new(),
        },
    ])
}

fn build_edge_case_snapshot(now: u64) -> Result<DashboardSnapshot, Box<dyn Error>> {
    let mut providers = build_active_edge_providers(now)?;
    providers.push(ProviderSnapshot {
        id: ProviderId::GrokUltra,
        display_name: NonEmptyLabel::new("Grok Ultra")?,
        short_code: NonEmptyLabel::new("Grok")?,
        account_label: None,
        account_active: None,
        source_health: SourceHealth::ParseError,
        detected_path: None,
        state: ProviderState::Degraded {
            reason: NonEmptyLabel::new("err\\path\t[timeout]: -1")?,
        },
        last_attempt: Some(RefreshAttempt {
            kind: RefreshAttemptKind::TransientError,
            attempted_at_unix_secs: now,
            detail: Some(NonEmptyLabel::new("stderr")?),
            retry_after_unix_secs: None,
        }),
        reset_tokens: None,
        quota_model: None,
        credit_balances: Vec::new(),
    });
    providers.push(ProviderSnapshot {
        id: ProviderId::OpenCodeGo,
        display_name: NonEmptyLabel::new("OpenCode Go")?,
        short_code: NonEmptyLabel::new("OpenCode")?,
        account_label: None,
        account_active: None,
        source_health: SourceHealth::DetectedNoApi,
        detected_path: None,
        state: ProviderState::Unconfigured {
            hint: NonEmptyLabel::new("configure allowance.json")?,
        },
        last_attempt: Some(RefreshAttempt {
            kind: RefreshAttemptKind::DisconnectIncomplete,
            attempted_at_unix_secs: now,
            detail: Some(NonEmptyLabel::new("true")?),
            retry_after_unix_secs: None,
        }),
        reset_tokens: None,
        quota_model: None,
        credit_balances: Vec::new(),
    });
    Ok(build_dashboard(now, providers))
}

#[test]
fn toon_scalar_quoting_and_escaping_round_trip() -> Result<(), Box<dyn Error>> {
    let unquoted = [
        "Claude & GPT",
        "Claude Pro",
        "obs-0123456789ab",
        "auth-expired",
        "v1.6.0",
        "NaN",
        "Infinity",
    ];
    for raw in unquoted {
        let encoded = encode_toon_scalar(raw);
        assert_eq!(encoded, raw, "expected {raw:?} to stay unquoted");
        assert_eq!(parse_toon_scalar(&encoded)?, ToonVal::Str(raw.to_owned()));
    }

    let quoted = [
        "",
        " lead",
        "trail ",
        "  ",
        "-",
        "-dash",
        "#",
        "#comment",
        "null",
        "true",
        "false",
        "42",
        "0",
        "-7",
        "05",
        "3.140",
        "03.14",
        ".5",
        "5.",
        "0.0",
        "-3.14",
        "+3.14",
        "1e5",
        "1e999",
        "a,b",
        "a:b",
        "say \"hi\"",
        "C:\\dir\\file",
        "line1\nline2",
        "line1\r\nline2",
        "col1\tcol2",
        "arr[0]",
        "obj{k}",
    ];
    for raw in quoted {
        let encoded = encode_toon_scalar(raw);
        assert!(
            encoded.starts_with('"') && encoded.ends_with('"'),
            "expected {raw:?} to be quoted, got {encoded:?}"
        );
        assert!(
            !encoded.contains('\n') && !encoded.contains('\r') && !encoded.contains('\t'),
            "encoded scalar must stay single-line: {encoded:?}"
        );
        assert_eq!(parse_toon_scalar(&encoded)?, ToonVal::Str(raw.to_owned()));
    }

    for raw in ["3.14", "0.0025", "4.2", "0.000001"] {
        assert_eq!(parse_toon_scalar(raw)?, ToonVal::Decimal(raw.to_owned()));
    }

    let sanitized_esc = encode_toon_scalar("esc\x1b[31m");
    assert_eq!(sanitized_esc, "\"esc [31m\"");
    assert_eq!(
        parse_toon_scalar(&sanitized_esc)?,
        ToonVal::Str("esc [31m".to_owned())
    );

    let sanitized_sep = encode_toon_scalar("a\u{2028}b");
    assert_eq!(sanitized_sep, "\"a b\"");
    assert_eq!(
        parse_toon_scalar(&sanitized_sep)?,
        ToonVal::Str("a b".to_owned())
    );

    Ok(())
}

#[test]
fn toon_test_parser_rejects_malformed_scalars_and_documents() {
    let invalid_scalars = [
        "",
        " lead",
        "trail ",
        "-",
        "-dash",
        "-7",
        "+5",
        "#",
        "#comment",
        "05",
        "3.140",
        "03.14",
        ".5",
        "5.",
        "0.0",
        "-3.14",
        "+3.14",
        "1e5",
        "1e999",
        "a,b",
        "a:b",
        "a\"b",
        "a\\b",
        "a[0]",
        "a]b",
        "a{k}",
        "a}b",
        "\"raw\nline\"",
        "\"raw\rline\"",
        "\"raw\ttab\"",
        "\"raw\x1besc\"",
        "\"raw\u{2028}sep\"",
        "\"raw\u{2029}sep\"",
    ];
    for raw in invalid_scalars {
        assert!(
            parse_toon_scalar(raw).is_err(),
            "expected parse_toon_scalar to reject {raw:?}"
        );
    }

    let invalid_docs = [
        "schema_version: 1\r\nactive: 0",
        "  schema_version: 1",
        "bottleneck:\n    provider: claude_pro",
        "providers[1]{id}:\n    claude_pro",
        "active: 1\nactive: 2",
        "bottleneck:\n  provider: claude_pro\n  provider: grok_ultra",
        "bottleneck: null\nbottleneck: null",
        "bottleneck:\n  provider: claude_pro\nbottleneck: null",
        "providers[0]{id}:\nproviders[0]{id}:",
        "bottleneck:",
        "bottleneck:\nactive: 0",
        "providers[02]{id}:\n  claude_pro\n  grok_ultra",
        "providers[00]{id}:",
    ];
    for doc in invalid_docs {
        assert!(
            parse_toon_doc(doc).is_err(),
            "expected parse_toon_doc to reject {doc:?}"
        );
    }
}

fn build_all_enum_variants_snapshot(now: u64) -> Result<DashboardSnapshot, Box<dyn Error>> {
    let healths = [
        SourceHealth::LiveLocal,
        SourceHealth::WebSession,
        SourceHealth::BrowserExtension,
        SourceHealth::SnapshotCache,
        SourceHealth::DetectedNoApi,
        SourceHealth::Missing,
        SourceHealth::ParseError,
        SourceHealth::LiveLocal,
    ];
    let attempts = [
        RefreshAttemptKind::Ok,
        RefreshAttemptKind::AuthExpired,
        RefreshAttemptKind::NeedsAttention,
        RefreshAttemptKind::KeychainDenied,
        RefreshAttemptKind::RateLimited,
        RefreshAttemptKind::TransientError,
        RefreshAttemptKind::Stale,
        RefreshAttemptKind::DisconnectIncomplete,
    ];
    let window_kinds = [
        WindowKind::Rolling5h,
        WindowKind::Weekly7d,
        WindowKind::Monthly,
        WindowKind::DailyApi,
    ];
    let paces = [
        (Ratio::new(0.20)?, Some(Ratio::new(0.50)?)),
        (Ratio::new(0.85)?, Some(Ratio::new(0.30)?)),
        (Ratio::ONE, Some(Ratio::new(0.50)?)),
        (Ratio::new(0.40)?, None),
    ];

    let mut providers = Vec::new();
    for (idx, attempt_kind) in attempts.into_iter().enumerate() {
        let id = ProviderId::ALL[idx % ProviderId::ALL.len()];
        let state = match idx {
            6 => ProviderState::Degraded {
                reason: NonEmptyLabel::new("parse failure")?,
            },
            7 => ProviderState::Unconfigured {
                hint: NonEmptyLabel::new("configure provider")?,
            },
            _ => {
                let mut windows = Vec::new();
                if idx == 0 {
                    for (w_idx, kind) in window_kinds.into_iter().enumerate() {
                        let (used, elapsed) = paces[w_idx];
                        windows.push(make_quota_window(
                            kind,
                            None,
                            used,
                            elapsed,
                            WindowDuration::new(kind.default_duration_secs())?,
                            Some(now),
                            None,
                            None,
                        ));
                    }
                }
                ProviderState::Active {
                    plan_label: NonEmptyLabel::new("Plan")?,
                    windows,
                    sparkline: vec![],
                    allowance_history: Vec::new(),
                    top_attribution: None,
                }
            }
        };
        providers.push(ProviderSnapshot {
            id,
            display_name: NonEmptyLabel::new(id.display_name())?,
            short_code: NonEmptyLabel::new(id.short_code())?,
            account_label: None,
            account_active: None,
            source_health: healths[idx],
            detected_path: None,
            state,
            last_attempt: Some(RefreshAttempt {
                kind: attempt_kind,
                attempted_at_unix_secs: now,
                detail: None,
                retry_after_unix_secs: None,
            }),
            reset_tokens: None,
            quota_model: None,
            credit_balances: Vec::new(),
        });
    }
    Ok(build_dashboard(now, providers))
}

#[test]
fn toon_enum_slugs_match_json_serialization() -> Result<(), Box<dyn Error>> {
    let snap = build_all_enum_variants_snapshot(1_765_000_000)?;
    let json_val: serde_json::Value =
        serde_json::from_str(&render_status(&snap, OutputFormat::Json)?)?;
    let toon = render_status(&snap, OutputFormat::Toon)?;
    let parsed = parse_toon_doc(&toon)?;

    let prov_table = parsed
        .tables
        .get("providers")
        .ok_or("missing providers table")?;
    assert_eq!(prov_table.rows.len(), 8);
    for (idx, row) in prov_table.rows.iter().enumerate() {
        let json_id = json_val["providers"][idx]["id"]
            .as_str()
            .ok_or("missing json provider id")?;
        let json_status = json_val["providers"][idx]["state"]["status"]
            .as_str()
            .ok_or("missing json provider status")?;
        let json_health = json_val["providers"][idx]["source_health"]
            .as_str()
            .ok_or("missing json source_health")?;
        let json_attempt = json_val["providers"][idx]["last_attempt"]["kind"]
            .as_str()
            .ok_or("missing json attempt kind")?;
        assert_eq!(row[0], ToonVal::Str(json_id.to_owned()));
        assert_eq!(row[1], ToonVal::Str(json_status.to_owned()));
        assert_eq!(row[2], ToonVal::Str(json_health.to_owned()));
        assert_eq!(row[5], ToonVal::Null);
        assert_eq!(row[6], ToonVal::Str(json_attempt.to_owned()));
    }

    let win_table = parsed
        .tables
        .get("windows")
        .ok_or("missing windows table")?;
    assert_eq!(win_table.rows.len(), 4);
    for (idx, row) in win_table.rows.iter().enumerate() {
        let json_kind = json_val["providers"][0]["state"]["windows"][idx]["kind"]
            .as_str()
            .ok_or("missing json window kind")?;
        let json_pace = json_val["providers"][0]["state"]["windows"][idx]["pace"]["kind"]
            .as_str()
            .ok_or("missing json pace kind")?;
        assert_eq!(row[2], ToonVal::Str(json_kind.to_owned()));
        assert_eq!(row[8], ToonVal::Str(json_pace.to_owned()));
    }

    let b = parsed.bottleneck.as_ref().ok_or("missing bottleneck")?;
    let json_b_prov = json_val["bottleneck"]["provider_id"]
        .as_str()
        .ok_or("missing json bottleneck provider_id")?;
    let json_b_window = json_val["bottleneck"]["window_kind"]
        .as_str()
        .ok_or("missing json bottleneck window_kind")?;
    let json_b_pace = json_val["bottleneck"]["pace"]["kind"]
        .as_str()
        .ok_or("missing json bottleneck pace kind")?;
    let json_b_health = json_val["bottleneck"]["source_health"]
        .as_str()
        .ok_or("missing json bottleneck source_health")?;
    assert_eq!(
        b.get("provider"),
        Some(&ToonVal::Str(json_b_prov.to_owned()))
    );
    assert_eq!(
        b.get("window"),
        Some(&ToonVal::Str(json_b_window.to_owned()))
    );
    assert_eq!(b.get("pace"), Some(&ToonVal::Str(json_b_pace.to_owned())));
    assert_eq!(
        b.get("health"),
        Some(&ToonVal::Str(json_b_health.to_owned()))
    );

    Ok(())
}

fn build_empty_windows_snapshot(now: u64) -> Result<DashboardSnapshot, Box<dyn Error>> {
    Ok(build_dashboard(
        now,
        vec![
            ProviderSnapshot {
                id: ProviderId::GrokUltra,
                display_name: NonEmptyLabel::new("Grok Ultra")?,
                short_code: NonEmptyLabel::new("Grok")?,
                account_label: None,
                account_active: None,
                source_health: SourceHealth::ParseError,
                detected_path: None,
                state: ProviderState::Degraded {
                    reason: NonEmptyLabel::new("malformed json")?,
                },
                last_attempt: None,
                reset_tokens: None,
                quota_model: None,
                credit_balances: Vec::new(),
            },
            ProviderSnapshot {
                id: ProviderId::GitHubCopilot,
                display_name: NonEmptyLabel::new("GitHub Copilot")?,
                short_code: NonEmptyLabel::new("Copilot")?,
                account_label: None,
                account_active: None,
                source_health: SourceHealth::Missing,
                detected_path: None,
                state: ProviderState::Unconfigured {
                    hint: NonEmptyLabel::new("run gh auth login")?,
                },
                last_attempt: None,
                reset_tokens: None,
                quota_model: None,
                credit_balances: Vec::new(),
            },
        ],
    ))
}

#[test]
fn toon_empty_windows_and_null_bottleneck_without_evaluated_at() -> Result<(), Box<dyn Error>> {
    let empty_snap = build_empty_windows_snapshot(1_765_000_000_u64)?;

    let toon = render_status(&empty_snap, OutputFormat::Toon)?;
    assert!(!toon.contains("evaluated_at:"));
    assert!(toon.contains("bottleneck: null"));
    assert!(toon.contains(
        "providers[2]{id,status,health,plan,account,account_active,attempt,resets_avail,note,quota_model}:"
    ));
    assert!(toon.contains(
        "windows[0]{provider,account,kind,pool,window_secs,used_pct,resets_in,resets_at,pace,observed_at,cost_usd,budget_usd,is_local_budget}:"
    ));

    let parsed = parse_toon_doc(&toon)?;
    assert_eq!(
        parsed.scalars.get("schema_version"),
        Some(&ToonVal::Int(i64::from(empty_snap.schema_version)))
    );
    assert_eq!(
        parsed.scalars.get("captured_at"),
        Some(&ToonVal::Int(1_765_000_000))
    );
    assert!(!parsed.scalars.contains_key("evaluated_at"));
    assert_eq!(parsed.scalars.get("active"), Some(&ToonVal::Int(0)));
    assert_eq!(parsed.scalars.get("degraded"), Some(&ToonVal::Int(1)));
    assert_eq!(parsed.scalars.get("total"), Some(&ToonVal::Int(2)));
    assert!(parsed.bottleneck.is_none());

    let prov = parsed
        .tables
        .get("providers")
        .ok_or("missing providers table")?;
    assert_eq!(prov.rows.len(), 2);
    assert_eq!(
        prov.rows[0],
        vec![
            ToonVal::Str("grok_ultra".to_owned()),
            ToonVal::Str("degraded".to_owned()),
            ToonVal::Str("parse_error".to_owned()),
            ToonVal::Null,
            ToonVal::Null,
            ToonVal::Null,
            ToonVal::Null,
            ToonVal::Int(0),
            ToonVal::Str("malformed json".to_owned()),
            ToonVal::Null,
        ]
    );
    assert_eq!(
        prov.rows[1],
        vec![
            ToonVal::Str("git_hub_copilot".to_owned()),
            ToonVal::Str("unconfigured".to_owned()),
            ToonVal::Str("missing".to_owned()),
            ToonVal::Null,
            ToonVal::Null,
            ToonVal::Null,
            ToonVal::Null,
            ToonVal::Int(0),
            ToonVal::Null,
            ToonVal::Null,
        ]
    );

    let wins = parsed
        .tables
        .get("windows")
        .ok_or("missing windows table")?;
    assert_eq!(wins.rows.len(), 0);
    Ok(())
}

#[test]
fn toon_populated_bottleneck_and_evaluated_at_header() -> Result<(), Box<dyn Error>> {
    let now = 1_765_000_000_u64;
    let win = make_quota_window(
        WindowKind::Rolling5h,
        Some(NonEmptyLabel::new("Claude & GPT")?),
        Ratio::new(0.75)?,
        Some(Ratio::new(0.40)?),
        WindowDuration::ROLLING_5H,
        Some(now - 30),
        None,
        None,
    )
    .with_resets_at(Some(now + 10_800));
    let mut active_snap = build_dashboard(
        now,
        vec![ProviderSnapshot {
            id: ProviderId::GoogleUltra,
            display_name: NonEmptyLabel::new("Google Ultra")?,
            short_code: NonEmptyLabel::new("Gemini")?,
            account_label: Some(NonEmptyLabel::new("Work")?),
            account_active: None,
            source_health: SourceHealth::LiveLocal,
            detected_path: None,
            state: ProviderState::Active {
                plan_label: NonEmptyLabel::new("Google AI Ultra")?,
                windows: vec![win],
                sparkline: vec![75],
                allowance_history: Vec::new(),
                top_attribution: None,
            },
            last_attempt: None,
            reset_tokens: None,
            quota_model: None,
            credit_balances: Vec::new(),
        }],
    );
    active_snap.evaluated_at_unix_secs = Some(now + 120);

    let toon_active = render_status(&active_snap, OutputFormat::Toon)?;
    assert!(toon_active.contains("evaluated_at: 1765000120"));

    let parsed_active = parse_toon_doc(&toon_active)?;
    assert_eq!(
        parsed_active.scalars.get("evaluated_at"),
        Some(&ToonVal::Int(1_765_000_120))
    );
    let b = parsed_active
        .bottleneck
        .as_ref()
        .ok_or("expected populated bottleneck")?;
    assert_eq!(
        b.get("provider"),
        Some(&ToonVal::Str("google_ultra".to_owned()))
    );
    assert_eq!(
        b.get("pool"),
        Some(&ToonVal::Str("Claude & GPT".to_owned()))
    );
    assert_eq!(
        b.get("window"),
        Some(&ToonVal::Str("rolling_5h".to_owned()))
    );
    assert_eq!(b.get("used_pct"), Some(&ToonVal::Int(75)));
    assert_eq!(b.get("resets_in"), Some(&ToonVal::Int(10_800)));
    assert_eq!(b.get("pace"), Some(&ToonVal::Str("burning_hot".to_owned())));
    assert_eq!(
        b.get("health"),
        Some(&ToonVal::Str("live_local".to_owned()))
    );
    assert!(matches!(b.get("obs_id"), Some(ToonVal::Str(s)) if s.starts_with("obs-")));
    assert_eq!(b.get("account"), Some(&ToonVal::Str("Work".to_owned())));
    assert_eq!(b.get("observed_at"), Some(&ToonVal::Int(1_764_999_970)));
    Ok(())
}

#[test]
fn toon_provider_rows_attempts_reset_tokens_and_escaping() -> Result<(), Box<dyn Error>> {
    let snap = build_edge_case_snapshot(1_765_000_000)?;
    let toon = render_status(&snap, OutputFormat::Toon)?;
    let parsed = parse_toon_doc(&toon)?;

    let prov = parsed
        .tables
        .get("providers")
        .ok_or("missing providers table")?;
    assert_eq!(prov.rows.len(), 4);
    assert_eq!(
        prov.rows[0],
        vec![
            ToonVal::Str("claude_pro".to_owned()),
            ToonVal::Str("active".to_owned()),
            ToonVal::Str("snapshot_cache".to_owned()),
            ToonVal::Str("Pro, Max".to_owned()),
            ToonVal::Str("null".to_owned()),
            ToonVal::Null,
            ToonVal::Str("stale".to_owned()),
            ToonVal::Int(3),
            ToonVal::Str("cached: 45m, \"stale\"\nretry".to_owned()),
            ToonVal::Null,
        ]
    );
    assert_eq!(
        prov.rows[1],
        vec![
            ToonVal::Str("chat_gpt_plus".to_owned()),
            ToonVal::Str("active".to_owned()),
            ToonVal::Str("web_session".to_owned()),
            ToonVal::Str("Plus".to_owned()),
            ToonVal::Str("team:ops".to_owned()),
            ToonVal::Null,
            ToonVal::Str("ok".to_owned()),
            ToonVal::Int(0),
            ToonVal::Null,
            ToonVal::Null,
        ]
    );
    assert_eq!(
        prov.rows[2],
        vec![
            ToonVal::Str("grok_ultra".to_owned()),
            ToonVal::Str("degraded".to_owned()),
            ToonVal::Str("parse_error".to_owned()),
            ToonVal::Null,
            ToonVal::Null,
            ToonVal::Null,
            ToonVal::Str("transient_error".to_owned()),
            ToonVal::Int(0),
            ToonVal::Str("err\\path\t[timeout]: -1".to_owned()),
            ToonVal::Null,
        ]
    );
    assert_eq!(
        prov.rows[3],
        vec![
            ToonVal::Str("open_code_go".to_owned()),
            ToonVal::Str("unconfigured".to_owned()),
            ToonVal::Str("detected_no_api".to_owned()),
            ToonVal::Null,
            ToonVal::Null,
            ToonVal::Null,
            ToonVal::Str("disconnect_incomplete".to_owned()),
            ToonVal::Int(0),
            ToonVal::Str("true".to_owned()),
            ToonVal::Null,
        ]
    );
    Ok(())
}

#[test]
fn toon_degraded_disconnect_incomplete_prefers_attempt_detail_over_reason()
-> Result<(), Box<dyn Error>> {
    let now = 1_765_000_000_u64;
    let snap = build_dashboard(
        now,
        vec![
            ProviderSnapshot {
                id: ProviderId::ClaudePro,
                display_name: NonEmptyLabel::new("Claude Pro")?,
                short_code: NonEmptyLabel::new("Claude")?,
                account_label: None,
                account_active: None,
                source_health: SourceHealth::WebSession,
                detected_path: None,
                state: ProviderState::Degraded {
                    reason: NonEmptyLabel::new("stale web session")?,
                },
                last_attempt: Some(RefreshAttempt {
                    kind: RefreshAttemptKind::DisconnectIncomplete,
                    attempted_at_unix_secs: now,
                    detail: Some(NonEmptyLabel::new("retry disconnect to clear cookies")?),
                    retry_after_unix_secs: None,
                }),
                reset_tokens: None,
                quota_model: None,
                credit_balances: Vec::new(),
            },
            ProviderSnapshot {
                id: ProviderId::GrokUltra,
                display_name: NonEmptyLabel::new("Grok Ultra")?,
                short_code: NonEmptyLabel::new("Grok")?,
                account_label: None,
                account_active: None,
                source_health: SourceHealth::WebSession,
                detected_path: None,
                state: ProviderState::Degraded {
                    reason: NonEmptyLabel::new("fallback degraded reason")?,
                },
                last_attempt: Some(RefreshAttempt {
                    kind: RefreshAttemptKind::DisconnectIncomplete,
                    attempted_at_unix_secs: now,
                    detail: None,
                    retry_after_unix_secs: None,
                }),
                reset_tokens: None,
                quota_model: None,
                credit_balances: Vec::new(),
            },
        ],
    );

    let toon = render_status(&snap, OutputFormat::Toon)?;
    let parsed = parse_toon_doc(&toon)?;
    let prov = parsed
        .tables
        .get("providers")
        .ok_or("missing providers table")?;
    assert_eq!(prov.rows.len(), 2);
    assert_eq!(
        prov.rows[0][6],
        ToonVal::Str("disconnect_incomplete".to_owned())
    );
    assert_eq!(
        prov.rows[0][8],
        ToonVal::Str("retry disconnect to clear cookies".to_owned())
    );
    assert_eq!(
        prov.rows[1][6],
        ToonVal::Str("disconnect_incomplete".to_owned())
    );
    assert_eq!(
        prov.rows[1][8],
        ToonVal::Str("fallback degraded reason".to_owned())
    );
    Ok(())
}

#[test]
fn toon_reset_tokens_expire_against_evaluated_at() -> Result<(), Box<dyn Error>> {
    let captured_at = 1_765_000_000_u64;
    let evaluated_at = captured_at + 200;
    let make_provider =
        |id: ProviderId, count: u16, expires_at: u64| -> Result<ProviderSnapshot, Box<dyn Error>> {
            Ok(ProviderSnapshot {
                id,
                display_name: NonEmptyLabel::new(id.display_name())?,
                short_code: NonEmptyLabel::new(id.short_code())?,
                account_label: None,
                account_active: None,
                source_health: SourceHealth::LiveLocal,
                detected_path: None,
                state: ProviderState::Active {
                    plan_label: NonEmptyLabel::new("Plan")?,
                    windows: vec![],
                    sparkline: vec![],
                    allowance_history: Vec::new(),
                    top_attribution: None,
                },
                last_attempt: None,
                reset_tokens: Some(ResetTokensSummary {
                    available_count: count,
                    usable_now: true,
                    requires_limit: false,
                    earliest_expires_at_unix_secs: Some(expires_at),
                    scope_label: None,
                    redeem_hint: None,
                }),
                quota_model: None,
                credit_balances: Vec::new(),
            })
        };

    let mut snap = build_dashboard(
        captured_at,
        vec![
            make_provider(ProviderId::ClaudePro, 3, captured_at + 100)?,
            make_provider(ProviderId::ChatGptPlus, 2, evaluated_at)?,
            make_provider(ProviderId::GoogleUltra, 1, evaluated_at + 1)?,
        ],
    );
    snap.evaluated_at_unix_secs = Some(evaluated_at);

    let toon = render_status(&snap, OutputFormat::Toon)?;
    let parsed = parse_toon_doc(&toon)?;
    let prov = parsed
        .tables
        .get("providers")
        .ok_or("missing providers table")?;
    assert_eq!(prov.rows.len(), 3);
    assert_eq!(prov.rows[0][7], ToonVal::Int(0));
    assert_eq!(prov.rows[1][7], ToonVal::Int(0));
    assert_eq!(prov.rows[2][7], ToonVal::Int(1));
    Ok(())
}

#[test]
fn toon_window_rows_escaping_and_pace_states() -> Result<(), Box<dyn Error>> {
    let snap = build_edge_case_snapshot(1_765_000_000)?;
    let toon = render_status(&snap, OutputFormat::Toon)?;
    let parsed = parse_toon_doc(&toon)?;

    let wins = parsed
        .tables
        .get("windows")
        .ok_or("missing windows table")?;
    assert_eq!(wins.rows.len(), 3);
    assert_eq!(
        wins.rows[0],
        vec![
            ToonVal::Str("claude_pro".to_owned()),
            ToonVal::Str("null".to_owned()),
            ToonVal::Str("rolling_5h".to_owned()),
            ToonVal::Str("Claude & GPT".to_owned()),
            ToonVal::Int(18_000),
            ToonVal::Int(55),
            ToonVal::Int(9_000),
            ToonVal::Int(1_765_009_000),
            ToonVal::Str("burning_hot".to_owned()),
            ToonVal::Int(1_764_999_940),
            ToonVal::Null,
            ToonVal::Null,
            ToonVal::Bool(false),
        ]
    );
    assert_eq!(
        wins.rows[1],
        vec![
            ToonVal::Str("claude_pro".to_owned()),
            ToonVal::Str("null".to_owned()),
            ToonVal::Str("weekly_7d".to_owned()),
            ToonVal::Str("42".to_owned()),
            ToonVal::Int(604_800),
            ToonVal::Int(30),
            ToonVal::Null,
            ToonVal::Null,
            ToonVal::Str("unknown".to_owned()),
            ToonVal::Null,
            ToonVal::Null,
            ToonVal::Null,
            ToonVal::Bool(false),
        ]
    );
    assert_eq!(
        wins.rows[2],
        vec![
            ToonVal::Str("chat_gpt_plus".to_owned()),
            ToonVal::Str("team:ops".to_owned()),
            ToonVal::Str("monthly".to_owned()),
            ToonVal::Str("-pool:x,y".to_owned()),
            ToonVal::Int(2_592_000),
            ToonVal::Int(100),
            ToonVal::Null,
            ToonVal::Null,
            ToonVal::Str("exhausted".to_owned()),
            ToonVal::Int(1_765_000_000),
            ToonVal::Null,
            ToonVal::Null,
            ToonVal::Bool(false),
        ]
    );
    Ok(())
}

#[test]
fn cli_e2e_status_toon_and_byte_size_savings_vs_json() -> Result<(), Box<dyn Error>> {
    let fixture = full_active_fixture_dir();
    let json_out = run_pace(&[
        "status",
        "--format",
        "json",
        "--fixture-dir",
        &fixture,
        "--now",
        "1765000000",
    ])?;
    let toon_out = run_pace(&[
        "status",
        "--format",
        "toon",
        "--fixture-dir",
        &fixture,
        "--now",
        "1765000000",
    ])?;

    let json_snap: DashboardSnapshot = serde_json::from_str(&json_out)?;
    let json_raw: serde_json::Value = serde_json::from_str(&json_out)?;
    let parsed = parse_toon_doc(&toon_out)?;

    assert_eq!(
        parsed.scalars.get("schema_version"),
        Some(&ToonVal::Int(i64::from(json_snap.schema_version)))
    );
    assert_eq!(
        parsed.scalars.get("captured_at"),
        Some(&ToonVal::Int(1_765_000_000))
    );
    assert_eq!(parsed.scalars.get("active"), Some(&ToonVal::Int(5)));
    assert_eq!(parsed.scalars.get("degraded"), Some(&ToonVal::Int(0)));
    assert_eq!(parsed.scalars.get("total"), Some(&ToonVal::Int(6)));

    let b = parsed
        .bottleneck
        .as_ref()
        .ok_or("expected bottleneck in full_active fixture")?;
    let expected_provider = json_raw["bottleneck"]["provider_id"]
        .as_str()
        .ok_or("missing bottleneck provider_id in json")?;
    assert_eq!(
        b.get("provider"),
        Some(&ToonVal::Str(expected_provider.to_owned()))
    );

    let prov = parsed
        .tables
        .get("providers")
        .ok_or("missing providers table")?;
    assert_eq!(prov.rows.len(), 6);
    assert_eq!(prov.columns, PROVIDER_COLUMNS);

    let wins = parsed
        .tables
        .get("windows")
        .ok_or("missing windows table")?;
    let expected_window_count: usize = json_snap
        .providers
        .iter()
        .map(|p| match &p.state {
            ProviderState::Active { windows, .. } => windows.len(),
            ProviderState::Degraded { .. } | ProviderState::Unconfigured { .. } => 0,
        })
        .sum();
    assert_eq!(wins.rows.len(), expected_window_count);
    assert!(expected_window_count > 0);
    assert_eq!(wins.columns, WINDOW_COLUMNS);

    let compact_json = serde_json::to_string(&json_snap)?;
    let pretty_bytes = json_out.trim_end_matches('\n').len();
    let compact_bytes = compact_json.len();
    let toon_bytes = toon_out.trim_end_matches('\n').len();
    let pretty_tok = count_token_proxy(&json_out);
    let compact_tok = count_token_proxy(&compact_json);
    let toon_tok = count_token_proxy(&toon_out);
    eprintln!(
        "status full_active: pretty_json={pretty_bytes}B ({pretty_tok} tok), compact_json={compact_bytes}B ({compact_tok} tok), toon={toon_bytes}B ({toon_tok} tok) | vs pretty: {}B / {} tok | vs compact: {}B / {} tok",
        format_pct_delta(pretty_bytes, toon_bytes),
        format_pct_delta(pretty_tok, toon_tok),
        format_pct_delta(compact_bytes, toon_bytes),
        format_pct_delta(compact_tok, toon_tok),
    );
    assert!(
        toon_bytes * 100 <= pretty_bytes * 60,
        "expected TOON ({toon_bytes} B) to stay <= 60% of pretty JSON ({pretty_bytes} B)"
    );
    Ok(())
}

fn count_token_proxy(text: &str) -> usize {
    let mut chars = text.chars().peekable();
    let mut count = 0_usize;
    while let Some(ch) = chars.next() {
        if ch.is_whitespace() {
            continue;
        }
        count += 1;
        if ch.is_ascii_digit() {
            while chars.peek().is_some_and(char::is_ascii_digit) {
                let _ = chars.next();
            }
        } else if ch.is_ascii_alphabetic() {
            while chars.peek().is_some_and(char::is_ascii_alphabetic) {
                let _ = chars.next();
            }
        } else if ch.is_alphanumeric() {
            while chars
                .peek()
                .is_some_and(|c| !c.is_ascii() && c.is_alphanumeric())
            {
                let _ = chars.next();
            }
        }
    }
    count
}

fn format_pct_delta(baseline: usize, candidate: usize) -> String {
    if baseline == 0 {
        return "0.0%".to_owned();
    }
    if candidate <= baseline {
        let tenths = (baseline - candidate).saturating_mul(1_000) / baseline;
        format!("-{}.{}%", tenths / 10, tenths % 10)
    } else {
        let tenths = (candidate - baseline).saturating_mul(1_000) / baseline;
        format!("+{}.{}%", tenths / 10, tenths % 10)
    }
}

#[test]
fn toon_multi_account_rows_expose_account_active_flag() -> Result<(), Box<dyn Error>> {
    let now = 1_765_000_000_u64;
    let active_primary = ProviderSnapshot {
        id: ProviderId::ClaudePro,
        display_name: NonEmptyLabel::new("Claude Pro")?,
        short_code: NonEmptyLabel::new("Claude")?,
        account_label: Some(NonEmptyLabel::new("Personal")?),
        account_active: Some(true),
        source_health: SourceHealth::SnapshotCache,
        detected_path: None,
        state: ProviderState::Active {
            plan_label: NonEmptyLabel::new("Claude Max")?,
            windows: vec![],
            sparkline: vec![],
            allowance_history: Vec::new(),
            top_attribution: None,
        },
        last_attempt: None,
        reset_tokens: None,
        quota_model: None,
        credit_balances: Vec::new(),
    };
    let readonly_sibling = ProviderSnapshot {
        id: ProviderId::ClaudePro,
        display_name: NonEmptyLabel::new("Claude Pro")?,
        short_code: NonEmptyLabel::new("Claude")?,
        account_label: Some(NonEmptyLabel::new("Work")?),
        account_active: Some(false),
        source_health: SourceHealth::SnapshotCache,
        detected_path: None,
        state: ProviderState::Active {
            plan_label: NonEmptyLabel::new("Claude Team")?,
            windows: vec![],
            sparkline: vec![],
            allowance_history: Vec::new(),
            top_attribution: None,
        },
        last_attempt: None,
        reset_tokens: None,
        quota_model: None,
        credit_balances: Vec::new(),
    };
    let single = ProviderSnapshot {
        id: ProviderId::GrokUltra,
        display_name: NonEmptyLabel::new("Grok Ultra")?,
        short_code: NonEmptyLabel::new("Grok")?,
        account_label: None,
        account_active: None,
        source_health: SourceHealth::Missing,
        detected_path: None,
        state: ProviderState::Unconfigured {
            hint: NonEmptyLabel::new("install grok")?,
        },
        last_attempt: None,
        reset_tokens: None,
        quota_model: None,
        credit_balances: Vec::new(),
    };
    let snap = build_dashboard(now, vec![active_primary, readonly_sibling, single]);
    let toon = render_status(&snap, OutputFormat::Toon)?;
    let parsed = parse_toon_doc(&toon)?;
    let prov = parsed
        .tables
        .get("providers")
        .ok_or("missing providers table")?;
    assert_eq!(prov.columns, PROVIDER_COLUMNS);
    assert_eq!(prov.rows.len(), 3);
    assert_eq!(prov.rows[0][4], ToonVal::Str("Personal".to_owned()));
    assert_eq!(prov.rows[0][5], ToonVal::Bool(true));
    assert_eq!(prov.rows[1][4], ToonVal::Str("Work".to_owned()));
    assert_eq!(prov.rows[1][5], ToonVal::Bool(false));
    assert_eq!(prov.rows[2][4], ToonVal::Null);
    assert_eq!(prov.rows[2][5], ToonVal::Null);
    Ok(())
}

#[test]
fn toon_quotes_custom_provider_wire_ids_with_colons() -> Result<(), Box<dyn Error>> {
    let now = 1_765_000_000;
    let custom_id = ProviderId::Custom(pace_core::CustomProviderId::new("my-tool")?);
    let provider = ProviderSnapshot {
        id: custom_id,
        display_name: NonEmptyLabel::new(custom_id.display_name())?,
        short_code: NonEmptyLabel::new(custom_id.short_code())?,
        account_label: None,
        account_active: None,
        source_health: SourceHealth::LiveLocal,
        detected_path: None,
        state: ProviderState::Active {
            plan_label: NonEmptyLabel::new("API")?,
            windows: vec![make_quota_window(
                WindowKind::Monthly,
                None,
                Ratio::new(0.65)?,
                Some(Ratio::new(0.5)?),
                WindowDuration::MONTHLY_30D,
                Some(now),
                None,
                None,
            )],
            sparkline: vec![10, 65],
            allowance_history: Vec::new(),
            top_attribution: None,
        },
        last_attempt: None,
        reset_tokens: None,
        quota_model: Some(pace_core::QuotaModel::CreditBalance),
        credit_balances: Vec::new(),
    };
    let snap = build_dashboard(now, vec![provider]);
    let toon = render_status(&snap, OutputFormat::Toon)?;
    assert!(toon.contains("  provider: \"custom:my-tool\""), "{toon}");
    let parsed = parse_toon_doc(&toon)?;
    let bottleneck = parsed.bottleneck.as_ref().ok_or("missing bottleneck")?;
    assert_eq!(
        bottleneck.get("provider"),
        Some(&ToonVal::Str("custom:my-tool".to_owned()))
    );
    let prov = parsed
        .tables
        .get("providers")
        .ok_or("missing providers table")?;
    assert_eq!(prov.rows[0][0], ToonVal::Str("custom:my-tool".to_owned()));
    assert_eq!(prov.rows[0][9], ToonVal::Str("credit_balance".to_owned()));
    let wins = parsed
        .tables
        .get("windows")
        .ok_or("missing windows table")?;
    assert_eq!(wins.rows[0][0], ToonVal::Str("custom:my-tool".to_owned()));
    Ok(())
}

#[test]
fn toon_renders_credit_balances_table_distinguishing_amounts() -> Result<(), Box<dyn Error>> {
    let now = 1_765_000_000_u64;
    let render_amount = |amount: f64| -> Result<String, Box<dyn Error>> {
        let bal =
            pace_core::CreditBalanceEntry::new("USD", Some(amount), None, None, None, Some(now))?;
        let provider = ProviderSnapshot {
            id: ProviderId::DeepSeek,
            display_name: NonEmptyLabel::new("DeepSeek")?,
            short_code: NonEmptyLabel::new("DeepSeek")?,
            account_label: Some(NonEmptyLabel::new("default")?),
            account_active: None,
            source_health: SourceHealth::LiveApi,
            detected_path: None,
            state: ProviderState::Active {
                plan_label: NonEmptyLabel::new("DeepSeek")?,
                windows: Vec::new(),
                sparkline: Vec::new(),
                allowance_history: Vec::new(),
                top_attribution: None,
            },
            last_attempt: None,
            reset_tokens: None,
            quota_model: Some(pace_core::QuotaModel::CreditBalance),
            credit_balances: vec![bal],
        };
        Ok(render_status(
            &build_dashboard(now, vec![provider]),
            OutputFormat::Toon,
        )?)
    };
    let toon_1 = render_amount(1.0)?;
    let toon_100 = render_amount(100.0)?;
    assert_ne!(toon_1, toon_100);
    assert!(
        toon_1
            .contains("credit_balances[1]{provider,account,currency,remaining,note,observed_at}:")
    );
    assert!(toon_1.contains("$1.00 USD"), "{toon_1}");
    assert!(toon_100.contains("$100.00 USD"), "{toon_100}");
    Ok(())
}

fn build_decision_parity_snapshot(now: u64) -> Result<DashboardSnapshot, Box<dyn Error>> {
    let win_pool = make_quota_window(
        WindowKind::Monthly,
        Some(NonEmptyLabel::new("Pool")?),
        Ratio::new(0.42)?,
        Some(Ratio::new(0.50)?),
        WindowDuration::MONTHLY_30D,
        Some(now - 90),
        Some(UsdAmount::new(4.2)?),
        Some(UsdAmount::new(10.0)?),
    );
    let win_local = make_quota_window(
        WindowKind::DailyApi,
        Some(NonEmptyLabel::new("Daily budget")?),
        Ratio::new(0.01)?,
        Some(Ratio::new(0.20)?),
        WindowDuration::DAILY_24H,
        Some(now - 15),
        Some(UsdAmount::new(0.0025)?),
        Some(UsdAmount::new(10.0)?),
    )
    .with_local_budget(true);
    let win_zero = make_quota_window(
        WindowKind::Rolling5h,
        None,
        Ratio::ZERO,
        Some(Ratio::new(0.10)?),
        WindowDuration::ROLLING_5H,
        None,
        Some(UsdAmount::ZERO),
        None,
    );
    let win_none = make_quota_window(
        WindowKind::Weekly7d,
        None,
        Ratio::new(0.80)?,
        Some(Ratio::new(0.40)?),
        WindowDuration::WEEKLY_7D,
        None,
        None,
        None,
    );

    let active_provider = |id: ProviderId,
                           plan: &str,
                           model: Option<QuotaModel>,
                           windows|
     -> Result<ProviderSnapshot, Box<dyn Error>> {
        Ok(ProviderSnapshot {
            id,
            display_name: NonEmptyLabel::new(id.display_name())?,
            short_code: NonEmptyLabel::new(id.short_code())?,
            account_label: None,
            account_active: None,
            source_health: SourceHealth::LiveLocal,
            detected_path: None,
            state: ProviderState::Active {
                plan_label: NonEmptyLabel::new(plan)?,
                windows,
                sparkline: Vec::new(),
                allowance_history: Vec::new(),
                top_attribution: None,
            },
            last_attempt: None,
            reset_tokens: None,
            quota_model: model,
            credit_balances: Vec::new(),
        })
    };

    Ok(build_dashboard(
        now,
        vec![
            active_provider(
                ProviderId::ClaudePro,
                "Claude Pro",
                Some(QuotaModel::SubscriptionWindow),
                vec![win_none, win_zero],
            )?,
            active_provider(
                ProviderId::OpenCodeGo,
                "OpenCode Go",
                Some(QuotaModel::CreditBalance),
                vec![win_pool, win_local],
            )?,
            active_provider(
                ProviderId::Cursor,
                "Cursor",
                Some(QuotaModel::LocalSessionOnly),
                vec![],
            )?,
            active_provider(ProviderId::GrokUltra, "Grok", None, vec![])?,
        ],
    ))
}

#[test]
fn toon_status_decision_fields_round_trip() -> Result<(), Box<dyn Error>> {
    let now = 1_765_000_000_u64;
    let snap = build_decision_parity_snapshot(now)?;
    let json_val: serde_json::Value =
        serde_json::from_str(&render_status(&snap, OutputFormat::Json)?)?;
    let parsed = parse_toon_doc(&render_status(&snap, OutputFormat::Toon)?)?;

    // Bottleneck is ClaudePro's 80% burning_hot win_none, whose observed_at is None.
    let b = parsed.bottleneck.as_ref().ok_or("missing bottleneck")?;
    assert_eq!(
        b.get("provider"),
        Some(&ToonVal::Str("claude_pro".to_owned()))
    );
    assert_eq!(b.get("observed_at"), Some(&ToonVal::Null));
    assert!(
        json_val["bottleneck"]
            .get("observed_at_unix_secs")
            .is_none()
    );

    // Verify present bottleneck.observed_at too.
    let mut with_obs_snap = build_dashboard(now, vec![snap.providers[1].clone()]);
    with_obs_snap.evaluated_at_unix_secs = Some(now + 10);
    let with_obs_json: serde_json::Value =
        serde_json::from_str(&render_status(&with_obs_snap, OutputFormat::Json)?)?;
    let with_obs_parsed = parse_toon_doc(&render_status(&with_obs_snap, OutputFormat::Toon)?)?;
    let b_obs = with_obs_parsed
        .bottleneck
        .as_ref()
        .ok_or("missing bottleneck")?;
    let expected_ts = with_obs_json["bottleneck"]["observed_at_unix_secs"]
        .as_i64()
        .ok_or("missing json bottleneck observed_at_unix_secs")?;
    assert_eq!(b_obs.get("observed_at"), Some(&ToonVal::Int(expected_ts)));

    let prov = parsed.tables.get("providers").ok_or("missing providers")?;
    assert_eq!(prov.columns, PROVIDER_COLUMNS);
    for (idx, expected_model) in [
        ToonVal::Str("subscription_window".to_owned()),
        ToonVal::Str("credit_balance".to_owned()),
        ToonVal::Str("local_session_only".to_owned()),
        ToonVal::Null,
    ]
    .into_iter()
    .enumerate()
    {
        assert_eq!(prov.rows[idx][9], expected_model);
        let json_model = json_val["providers"][idx]
            .get("quota_model")
            .and_then(serde_json::Value::as_str);
        match expected_model {
            ToonVal::Str(s) => assert_eq!(json_model, Some(s.as_str())),
            ToonVal::Null => assert_eq!(json_model, None),
            other => return Err(format!("unexpected quota_model val: {other:?}").into()),
        }
    }

    let wins = parsed.tables.get("windows").ok_or("missing windows")?;
    assert_eq!(wins.columns, WINDOW_COLUMNS);
    assert_eq!(wins.rows.len(), 4);
    assert_eq!(
        &wins.rows[0][10..=12],
        &[ToonVal::Null, ToonVal::Null, ToonVal::Bool(false)]
    );
    assert_eq!(
        &wins.rows[1][10..=12],
        &[ToonVal::Int(0), ToonVal::Null, ToonVal::Bool(false)]
    );
    assert_eq!(
        &wins.rows[2][10..=12],
        &[
            ToonVal::Decimal("4.2".to_owned()),
            ToonVal::Int(10),
            ToonVal::Bool(false),
        ]
    );
    assert_eq!(
        &wins.rows[3][10..=12],
        &[
            ToonVal::Decimal("0.0025".to_owned()),
            ToonVal::Int(10),
            ToonVal::Bool(true),
        ]
    );
    Ok(())
}
