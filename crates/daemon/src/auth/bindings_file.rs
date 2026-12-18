//! The session bindings file (MAR-145): who holds each session, kept beside
//! the pairing store so a daemon restart doesn't forget it.
//!
//! It holds session ids and principal keys (an issuer and a subject: a paired
//! machine's name, or `(local)`) and nothing else: no token, no hash. Reading
//! it tells you which machine holds which session, as the roster's attested
//! hosts already do. It's written owner-only, by rename.
//!
//! Fields are separated by tabs, one entry a line, after a version line:
//!
//! ```text
//! # marshal session bindings (MAR-145): who holds each session. No tokens.
//! v1
//! held <session> <issuer> <subject>
//! former <session> <issuer> <subject> <released at, ms>
//! ```

use std::{collections::HashMap, io, path::Path, sync::Arc};

const VERSION: &str = "v1";

type Owners = HashMap<Arc<str>, String>;
type Former = HashMap<Arc<str>, (String, i64)>;

fn field_ok(field: &str) -> bool {
    !field.is_empty() && !field.contains(['\t', '\n', '\r', '\u{0}'])
}

/// The file's text for these maps. An entry whose parts can't be written
/// (an empty part, or a tab, newline or NUL in one) is left out.
#[must_use]
pub fn render(owners: &Owners, former: &Former) -> String {
    let mut out =
        String::from("# marshal session bindings (MAR-145): who holds each session. No tokens.\n");
    out.push_str(VERSION);
    out.push('\n');
    let mut held: Vec<_> = owners.iter().collect();
    held.sort();
    for (session, key) in held {
        if let Some((issuer, subject)) = key.split_once('\u{0}')
            && [session.as_ref(), issuer, subject]
                .iter()
                .all(|f| field_ok(f))
        {
            out.push_str(&format!("held\t{session}\t{issuer}\t{subject}\n"));
        }
    }
    let mut gone: Vec<_> = former.iter().collect();
    gone.sort();
    for (session, (key, at)) in gone {
        if let Some((issuer, subject)) = key.split_once('\u{0}')
            && [session.as_ref(), issuer, subject]
                .iter()
                .all(|f| field_ok(f))
        {
            out.push_str(&format!("former\t{session}\t{issuer}\t{subject}\t{at}\n"));
        }
    }
    out
}

/// The maps in `text`, or why it can't be read: no version line, another
/// version, or any line that isn't one of the two kinds. All or nothing, so a
/// damaged file is never half believed.
pub fn parse(text: &str) -> Result<(Owners, Former), String> {
    let mut lines = text
        .lines()
        .map(str::trim_end)
        .filter(|l| !l.is_empty() && !l.starts_with('#'));
    match lines.next() {
        Some(VERSION) => {}
        Some(other) => return Err(format!("its version is {other:?}, not {VERSION}")),
        None => return Err("it has no version line".into()),
    }
    let (mut owners, mut former) = (Owners::new(), Former::new());
    for (n, line) in lines.enumerate() {
        let parts: Vec<&str> = line.split('\t').collect();
        match parts.as_slice() {
            ["held", session, issuer, subject]
                if [*session, *issuer, *subject].iter().all(|f| field_ok(f)) =>
            {
                owners.insert(Arc::from(*session), format!("{issuer}\u{0}{subject}"));
            }
            ["former", session, issuer, subject, at]
                if [*session, *issuer, *subject].iter().all(|f| field_ok(f)) =>
            {
                let at = at
                    .parse::<i64>()
                    .map_err(|_| format!("entry {} has a bad time", n + 1))?;
                former.insert(Arc::from(*session), (format!("{issuer}\u{0}{subject}"), at));
            }
            _ => return Err(format!("entry {} isn't a binding", n + 1)),
        }
    }
    Ok((owners, former))
}

/// Write `text` to `file` owner-only, by rename, so a reader never sees half.
pub fn write(file: &Path, text: &str) -> io::Result<()> {
    let dir = file.parent().unwrap_or(Path::new("."));
    std::fs::create_dir_all(dir)?;
    let tmp = dir.join(format!(
        ".{}.tmp.{}",
        file.file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("bindings"),
        std::process::id()
    ));
    {
        use std::io::Write as _;
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.mode(0o600);
        }
        let mut f = options.open(&tmp)?;
        f.write_all(text.as_bytes())?;
        f.sync_all()?;
    }
    std::fs::rename(tmp, file)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(subject: &str) -> String {
        format!("marshal-pairing\u{0}{subject}")
    }

    #[test]
    fn a_table_round_trips_and_holds_no_secret() {
        let mut owners = Owners::new();
        owners.insert(Arc::from("s-laptop"), key("laptop"));
        owners.insert(Arc::from("s-host"), key("(local)"));
        let mut former = Former::new();
        former.insert(Arc::from("s-gone"), (key("desk"), 1_797_000_000_000));
        let text = render(&owners, &former);
        assert!(text.starts_with("# marshal session bindings"));
        assert!(text.contains("held\ts-laptop\tmarshal-pairing\tlaptop\n"));
        assert_eq!(parse(&text).unwrap(), (owners, former));
    }

    #[test]
    fn an_entry_that_cant_be_written_is_left_out() {
        let mut owners = Owners::new();
        owners.insert(Arc::from("bad\tid"), key("laptop"));
        owners.insert(Arc::from("s-ok"), key("laptop"));
        let (read, _) = parse(&render(&owners, &Former::new())).unwrap();
        assert_eq!(read.len(), 1);
        assert!(read.contains_key("s-ok"));
    }

    #[test]
    fn a_damaged_file_is_not_half_believed() {
        assert!(parse("").is_err());
        assert!(parse("v2\nheld\ts\tmarshal-pairing\tlaptop\n").is_err());
        assert!(parse("v1\nheld\ts\tmarshal-pairing\tlaptop\ngarbage\n").is_err());
        assert!(parse("v1\nformer\ts\tmarshal-pairing\tlaptop\tsoon\n").is_err());
        assert!(parse("# just a comment\nv1\n").unwrap().0.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn it_is_written_owner_only_by_rename() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("pairing/bindings");
        write(&file, "v1\n").unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "v1\n");
        let mode = std::fs::metadata(&file).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        assert_eq!(
            std::fs::read_dir(file.parent().unwrap()).unwrap().count(),
            1,
            "no temp file left"
        );
    }
}
