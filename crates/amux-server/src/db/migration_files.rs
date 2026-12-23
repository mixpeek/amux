//! Which files in `migrations/` are timestamped migrations, and in what order.
//!
//! One implementation, used by `build.rs` (which embeds them) and by the tests
//! below. A new migration is `YYYYMMDDHHMMSS_name.sql` (UTC) and nothing else:
//! no number to claim and no list to edit, so two changes that each add one do
//! not conflict. Until 2026-12-23 every migration took the next integer and an
//! entry at the end of one array, so of two waiting lands the second always
//! conflicted, lost its place in line and was renumbered by hand.

use std::path::{Path, PathBuf};

/// The timestamped migrations in `dir`, oldest first: (version, name, path).
/// A four-digit file is a numbered one, listed in `migrate.rs`. Any other name
/// is an error, since a file nobody runs is a schema that silently lags.
pub fn timestamped(dir: &Path) -> Result<Vec<(i64, String, PathBuf)>, String> {
    let read = std::fs::read_dir(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let mut out: Vec<(i64, String, PathBuf)> = Vec::new();
    for entry in read {
        let path = entry.map_err(|e| e.to_string())?.path();
        if path.extension().and_then(|x| x.to_str()) != Some("sql") {
            continue;
        }
        let name = path.file_stem().and_then(|n| n.to_str()).unwrap_or_default().to_string();
        let digits = name.bytes().take_while(u8::is_ascii_digit).count();
        let named = name.as_bytes().get(digits) == Some(&b'_') && name.len() > digits + 1;
        match digits {
            4 if named => {}
            14 if named && is_time(&name[..14]) => {
                let version = name[..14].parse().map_err(|e| format!("{name}: {e}"))?;
                out.push((version, name, path));
            }
            _ => {
                return Err(format!(
                    "migrations/{name}.sql will not run: name it YYYYMMDDHHMMSS_what_it_does.sql, from `date -u +%Y%m%d%H%M%S`"
                ))
            }
        }
    }
    out.sort();
    match out.windows(2).find(|w| w[0].0 == w[1].0) {
        Some(w) => Err(format!("two migrations carry the time {}: {} and {}; give one a new time", w[0].0, w[0].1, w[1].1)),
        None => Ok(out),
    }
}

/// `20261223043000` is a time; `20261399000000` is a typo.
fn is_time(d: &str) -> bool {
    let n = |a: usize, b: usize| d[a..b].parse::<u32>().unwrap_or(u32::MAX);
    (2026..2100).contains(&n(0, 4)) && (1..=12).contains(&n(4, 6)) && (1..=31).contains(&n(6, 8))
        && n(8, 10) < 24 && n(10, 12) < 60 && n(12, 14) < 60
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir_with(names: &[&str]) -> tempfile::TempDir {
        let d = tempfile::tempdir().unwrap();
        for n in names {
            std::fs::write(d.path().join(n), "SELECT 1;").unwrap();
        }
        d
    }

    #[test]
    fn timestamped_files_are_found_in_time_order_and_numbered_ones_are_left_to_the_list() {
        let d = dir_with(&["20261224000000_b.sql", "0209_page_api_calls.sql", "20261223043000_a.sql", "README.md"]);
        let got: Vec<(i64, String)> = timestamped(d.path()).unwrap().into_iter().map(|(v, n, _)| (v, n)).collect();
        assert_eq!(got, vec![(20261223043000, "20261223043000_a".into()), (20261224000000, "20261224000000_b".into())]);
    }

    #[test]
    fn a_name_that_would_never_run_is_refused() {
        for bad in ["add_thing.sql", "210_thing.sql", "20261223_thing.sql", "20261399000000_x.sql", "20261223043000.sql", "20261223043000_.sql"] {
            let e = timestamped(dir_with(&[bad]).path()).unwrap_err();
            assert!(e.contains("date -u"), "{bad}: {e}");
        }
        let e = timestamped(dir_with(&["20261223043000_a.sql", "20261223043000_b.sql"]).path()).unwrap_err();
        assert!(e.contains("20261223043000_a") && e.contains("20261223043000_b"), "{e}");
    }
}
