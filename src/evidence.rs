//! Old evidence goes to compressed files. Nothing removed it: by 25.12 one repository's table
//! had 2.6 GiB, two thirds of its rows older than two weeks, on a Mac short of disk.
//!
//! `~/.config/citrus/evidence-days` turns it on: the days to keep and, after a space, the
//! directory of the archives. Once a day the agent writes the older rows of every repository
//! in the state database to a file, reads the file back, and only when its rows and checksum
//! match removes those rows. The newest proof of each target and kind stays whatever its age:
//! reuse does not touch `created`, so a check whose inputs never change has only an old one.

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use anyhow::{Context as _, Result, bail, ensure};
use postgres::{Client, IsolationLevel};
use sha2::{Digest as _, Sha256};

use crate::manifest::now;

const DAY: u64 = 24 * 3600;
const COLUMNS: &str = "target, kind, key, result, run, created, detail";
/// Rows removed by one statement: the queue writes evidence meanwhile.
const PART: usize = 500;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Keep {
    pub days: u64,
    pub dir: PathBuf,
}

pub fn home() -> Result<PathBuf> {
    std::env::var_os("HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .context("HOME is not set")
}

impl Keep {
    /// This machine's setting; `None`: nothing is archived.
    pub fn load() -> Result<Option<Keep>> {
        let home = home()?;
        let path = home.join(".config/citrus/evidence-days");
        match fs::read_to_string(&path) {
            Ok(text) => {
                Keep::parse(&text, &home).with_context(|| format!("read {}", path.display()))
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error).with_context(|| format!("read {}", path.display())),
        }
    }

    pub fn default_dir(home: &Path) -> PathBuf {
        home.join(".local/share/citrus/evidence")
    }

    fn parse(text: &str, home: &Path) -> Result<Option<Keep>> {
        let Some(line) = text
            .lines()
            .map(str::trim)
            .find(|line| !line.is_empty() && !line.starts_with('#'))
        else {
            return Ok(None);
        };
        let (days, dir) = line.split_once(char::is_whitespace).unwrap_or((line, ""));
        if days == "off" {
            return Ok(None);
        }
        let days: u64 = days
            .parse()
            .ok()
            .filter(|days| (1..=3650).contains(days))
            .with_context(|| format!("`{days}` is neither a number of days nor `off`"))?;
        let dir = match dir.trim() {
            "" => Keep::default_dir(home),
            dir => match dir.strip_prefix("~/") {
                Some(rest) => home.join(rest),
                None => PathBuf::from(dir),
            },
        };
        ensure!(dir.is_absolute(), "{} is not absolute", dir.display());
        Ok(Some(Keep { days, dir }))
    }
}

/// The rows and the checksum of an archive's text (`COPY ... TO STDOUT`, a line per row).
#[derive(Default)]
struct Sum {
    digest: Sha256,
    rows: u64,
}

impl Sum {
    fn add(&mut self, bytes: &[u8]) {
        self.digest.update(bytes);
        self.rows += bytes.iter().filter(|byte| **byte == b'\n').count() as u64;
    }

    fn close(self) -> (String, u64) {
        (hex::encode(self.digest.finalize()), self.rows)
    }
}

fn pump(from: &mut dyn Read, to: &mut dyn Write) -> Result<(String, u64)> {
    let mut sum = Sum::default();
    let mut buffer = vec![0; 1 << 20];
    loop {
        let read = from.read(&mut buffer)?;
        if read == 0 {
            return Ok(sum.close());
        }
        sum.add(&buffer[..read]);
        to.write_all(&buffer[..read])?;
    }
}

fn compress(from: &mut dyn Read, path: &Path) -> Result<(String, u64)> {
    let file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .with_context(|| format!("create {}", path.display()))?;
    let mut gzip = Command::new("nice")
        .args(["-n", "15", "gzip", "-c"])
        .stdin(Stdio::piped())
        .stdout(file)
        .spawn()
        .context("start gzip")?;
    let mut input = gzip.stdin.take().context("gzip has no input")?;
    let written = pump(from, &mut input);
    drop(input);
    let status = gzip.wait()?;
    let written = written?;
    ensure!(status.success(), "gzip exited with {status}");
    File::open(path)?.sync_all()?;
    Ok(written)
}

/// Decompress `path` (its name says `.xz` or gzip) into `to`.
fn read_back(path: &Path, to: &mut dyn Write) -> Result<(String, u64)> {
    let program = if path.extension().is_some_and(|ext| ext == "xz") {
        "xz"
    } else {
        "gzip"
    };
    let file = File::open(path).with_context(|| format!("open {}", path.display()))?;
    let mut child = Command::new(program)
        .arg("-dc")
        .stdin(file)
        .stdout(Stdio::piped())
        .spawn()
        .with_context(|| format!("start {program}"))?;
    let mut output = child.stdout.take().context("no output")?;
    let read = pump(&mut output, to);
    drop(output);
    let status = child.wait()?;
    let read = read?;
    ensure!(status.success(), "{program} exited with {status}");
    Ok(read)
}

/// The schemas with evidence in the state database.
fn schemas(client: &mut Client) -> Result<Vec<String>> {
    Ok(client
        .query(
            "select schemaname::text from pg_tables
             where tablename = 'evidence' and schemaname ~ '^citrus_[a-z0-9_]+$' order by 1",
            &[],
        )?
        .iter()
        .map(|row| row.get(0))
        .collect())
}

fn check_schema(schema: &str) -> Result<()> {
    ensure!(
        !schema.is_empty()
            && schema
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_'),
        "`{schema}` is no schema of Citrus"
    );
    Ok(())
}

#[derive(Debug, PartialEq, Eq)]
pub struct Archived {
    pub schema: String,
    pub file: PathBuf,
    pub rows: u64,
}

/// Archive and remove the evidence of every repository older than `keep` says.
pub fn archive_all(keep: &Keep) -> Result<Vec<Archived>> {
    let mut client = crate::pool::connect(&crate::state::database_url()?)?;
    let cut = now().saturating_sub(keep.days * DAY) as i64;
    let mut done = Vec::new();
    for schema in schemas(&mut client)? {
        done.extend(
            archive(&mut client, &schema, cut, &keep.dir, &|_| Ok(()))
                .with_context(|| format!("archive the evidence of {schema}"))?,
        );
    }
    Ok(done)
}

/// `written` sees the file before it is read back (tests spoil it there).
fn archive(
    client: &mut Client,
    schema: &str,
    cut: i64,
    dir: &Path,
    written: &dyn Fn(&Path) -> Result<()>,
) -> Result<Option<Archived>> {
    check_schema(schema)?;
    let lock = format!("{schema}.evidence archive");
    let alone: bool = client
        .query_one("select pg_try_advisory_lock(hashtext($1))", &[&lock])?
        .get(0);
    if !alone {
        return Ok(None);
    }
    let done = archive_locked(client, schema, cut, dir, written);
    let unlocked = client.execute("select pg_advisory_unlock(hashtext($1))", &[&lock]);
    let done = done?;
    unlocked?;
    Ok(done)
}

fn archive_locked(
    client: &mut Client,
    schema: &str,
    cut: i64,
    dir: &Path,
    written: &dyn Fn(&Path) -> Result<()>,
) -> Result<Option<Archived>> {
    crate::repo::private_dir(dir)?;
    let name = format!("{schema}-{}", crate::report::compact_utc(now()));
    let part = dir.join(format!("{name}.part"));
    let saved = save(client, schema, cut, &part, written);
    let (digest, rows) = match saved {
        Ok(Some(saved)) => saved,
        Ok(None) => return Ok(None),
        Err(error) => {
            let _ = fs::remove_file(&part);
            return Err(error);
        }
    };
    let file = dir.join(format!("{name}.copy.gz"));
    let sum = file.with_extension("sha");
    ensure!(!file.exists(), "{} is there already", file.display());
    fs::write(&sum, format!("{digest} {rows} {cut}\n"))?;
    File::open(&sum)?.sync_all()?;
    fs::rename(&part, &file)?;
    File::open(dir)?.sync_all()?;

    // Only what the file has: a row proven again meanwhile has another `created`.
    let remove = format!(
        "with part as (
             delete from evidence_old where ctid = any(array(select ctid from evidence_old limit {PART}))
             returning target, kind, key, created)
         delete from {schema}.evidence e using part p
         where e.target = p.target and e.kind = p.kind and e.key = p.key and e.created = p.created"
    );
    while client
        .query_one("select exists (select 1 from evidence_old)", &[])?
        .get(0)
    {
        client.execute(remove.as_str(), &[])?;
        std::thread::sleep(Duration::from_millis(20));
    }
    client.batch_execute("drop table evidence_old")?;
    // Later evidence takes the freed pages; the file itself does not shrink.
    client.batch_execute(&format!("vacuum (analyze) {schema}.evidence"))?;
    Ok(Some(Archived {
        schema: schema.to_owned(),
        file,
        rows,
    }))
}

/// Write the rows older than `cut` to `path` and read them back. Their keys stay in the
/// session's table `evidence_old`. `None`: there are none.
fn save(
    client: &mut Client,
    schema: &str,
    cut: i64,
    path: &Path,
    written: &dyn Fn(&Path) -> Result<()>,
) -> Result<Option<(String, u64)>> {
    client.batch_execute("drop table if exists pg_temp.evidence_old")?;
    // One snapshot for the keys and the copy.
    let mut tx = client
        .build_transaction()
        .isolation_level(IsolationLevel::RepeatableRead)
        .start()?;
    tx.batch_execute(&format!(
        "create temp table evidence_old as
         select target, kind, key, created from {schema}.evidence e
         where created < {cut} and exists (
             select 1 from {schema}.evidence n
             where n.target = e.target and n.kind = e.kind
               and (n.created, n.key) > (e.created, e.key))"
    ))?;
    let rows: i64 = tx
        .query_one("select count(*) from evidence_old", &[])?
        .get(0);
    if rows == 0 {
        return Ok(None);
    }
    let copied = {
        let mut reader = tx.copy_out(&format!(
            "copy (select {COLUMNS} from {schema}.evidence
                   join evidence_old using (target, kind, key, created)
                   order by target, kind, key) to stdout"
        ))?;
        compress(&mut reader, path)?
    };
    tx.commit()?;
    written(path)?;
    let back = read_back(path, &mut std::io::sink())?;
    if copied.1 != rows as u64 || back != copied {
        bail!(
            "{} does not hold what the database gave: {rows} rows wanted, {} written, {} read back; nothing is removed",
            path.display(),
            copied.1,
            back.1
        );
    }
    Ok(Some(copied))
}

/// Put an archive's rows back; those the table has stay as they are. Gives the rows put
/// back and the rows of the file.
pub fn restore(file: &Path, into: Option<&str>) -> Result<(u64, u64)> {
    let schema = match into {
        Some(schema) => schema.to_owned(),
        None => file
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(|name| name.rsplit_once('-'))
            .map(|(schema, _)| schema.to_owned())
            .filter(|schema| schema.starts_with("citrus_") && check_schema(schema).is_ok())
            .context("the file's name does not say its schema: pass --into <schema>")?,
    };
    let mut client = crate::pool::connect(&crate::state::database_url()?)?;
    restore_into(&mut client, file, &schema)
}

fn restore_into(client: &mut Client, file: &Path, schema: &str) -> Result<(u64, u64)> {
    check_schema(schema)?;
    let sum = file.with_extension("sha");
    let text = fs::read_to_string(&sum).with_context(|| format!("read {}", sum.display()))?;
    let mut words = text.split_whitespace();
    let (Some(digest), Some(rows)) = (words.next(), words.next()) else {
        bail!("{} has no checksum and row count", sum.display());
    };
    let rows: u64 = rows.parse().context("the row count")?;
    let mut tx = client.transaction()?;
    tx.batch_execute(&format!(
        "create temp table evidence_back (like {schema}.evidence) on commit drop"
    ))?;
    let read = {
        let mut writer = tx.copy_in(&format!("copy evidence_back ({COLUMNS}) from stdin"))?;
        let read = read_back(file, &mut writer)?;
        writer.finish()?;
        read
    };
    ensure!(
        read == (digest.to_owned(), rows),
        "{} is not what {} describes; nothing is restored",
        file.display(),
        sum.display()
    );
    let restored = tx.execute(
        &format!(
            "insert into {schema}.evidence ({COLUMNS}) select {COLUMNS} from evidence_back
             on conflict do nothing"
        ),
        &[],
    )?;
    tx.commit()?;
    Ok((restored, rows))
}

/// The agent's pass, once a day; it asks every hour.
pub fn daily() -> Result<Vec<Archived>> {
    let Some(keep) = Keep::load()? else {
        return Ok(Vec::new());
    };
    let mark = keep.dir.join("last-pass");
    let recent = fs::metadata(&mark)
        .and_then(|meta| meta.modified())
        .ok()
        .and_then(|at| at.elapsed().ok())
        .is_some_and(|age| age < Duration::from_secs(DAY));
    if recent {
        return Ok(Vec::new());
    }
    let done = archive_all(&keep)?;
    crate::repo::private_dir(&keep.dir)?;
    fs::write(&mark, format!("{}\n", crate::report::compact_utc(now())))?;
    Ok(done)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_setting_names_days_and_a_directory_or_turns_it_off() {
        let home = Path::new("/home/a");
        let parse = |text: &str| Keep::parse(text, home);
        let keep = |days, dir: &str| {
            Some(Keep {
                days,
                dir: dir.into(),
            })
        };
        assert_eq!(
            parse("# two weeks\n14\n").unwrap(),
            keep(14, "/home/a/.local/share/citrus/evidence")
        );
        assert_eq!(
            parse("30 ~/old proofs").unwrap(),
            keep(30, "/home/a/old proofs")
        );
        assert_eq!(parse("7 /srv/a").unwrap(), keep(7, "/srv/a"));
        for off in ["", "# 14\n", "off", "off /srv/a"] {
            assert_eq!(parse(off).unwrap(), None, "{off:?}");
        }
        for wrong in ["0", "-1", "two", "14 here"] {
            assert!(parse(wrong).is_err(), "{wrong:?}");
        }
    }

    /// Needs CITRUS_TEST_STATE, as the CLI tests.
    #[test]
    fn old_evidence_leaves_only_with_a_file_that_reads_back_and_returns_from_it() {
        let Ok(url) = std::env::var("CITRUS_TEST_STATE") else {
            eprintln!("CITRUS_TEST_STATE is not set: skipped");
            return;
        };
        let schema = format!("citrus_evidence_{}", std::process::id());
        drop(crate::state::Store::open_schema(&url, &schema).unwrap());
        let mut client = crate::pool::connect(&url).unwrap();
        let detail = "a\tb\\c\nd";
        for (target, kind, key, created) in [
            ("often", "inputs", "one", 100_i64),
            ("often", "inputs", "two", 200),
            ("often", "inputs", "new", 5000),
            // The only proof of a check whose inputs never change.
            ("still", "inputs", "one", 100),
            ("still", "snapshot", "one", 100),
            ("still", "snapshot", "two", 100),
        ] {
            client
                .execute(
                    &format!(
                        "insert into {schema}.evidence ({COLUMNS}) values ($1, $2, $3, 'passed', 'r-1', $4, $5)"
                    ),
                    &[&target, &kind, &key, &created, &detail],
                )
                .unwrap();
        }
        let left = |client: &mut Client| -> Vec<String> {
            client
                .query(
                    &format!(
                        "select target || ' ' || kind || ' ' || key from {schema}.evidence
                         where detail = $1 order by 1"
                    ),
                    &[&detail],
                )
                .unwrap()
                .iter()
                .map(|row| row.get(0))
                .collect()
        };
        let all = left(&mut client);
        assert_eq!(all.len(), 6);
        let dir = tempfile::tempdir().unwrap();
        let files = || fs::read_dir(dir.path()).unwrap().count();

        // Another text of as many rows, whole as a file.
        let other = |path: &Path| -> Result<()> {
            let made = Command::new("sh")
                .args(["-c", "printf 'x\\ny\\nz\\n' | gzip -c > \"$1\"", "sh"])
                .arg(path)
                .status()?;
            ensure!(made.success());
            Ok(())
        };
        let cut_short = |path: &Path| -> Result<()> {
            let file = OpenOptions::new().write(true).open(path)?;
            file.set_len(file.metadata()?.len() / 2)?;
            Ok(())
        };
        let spoilers: [&dyn Fn(&Path) -> Result<()>; 2] = [&other, &cut_short];
        for spoil in spoilers {
            let refused = archive(&mut client, &schema, 1000, dir.path(), spoil);
            assert!(refused.is_err(), "{refused:?}");
            assert_eq!(left(&mut client), all);
            assert_eq!(files(), 0);
        }

        let done = archive(&mut client, &schema, 1000, dir.path(), &|_| Ok(()))
            .unwrap()
            .unwrap();
        assert_eq!(done.rows, 3);
        assert_eq!(
            left(&mut client),
            ["often inputs new", "still inputs one", "still snapshot two"]
        );
        let again = archive(&mut client, &schema, 1000, dir.path(), &|_| Ok(())).unwrap();
        assert_eq!(again, None);

        assert_eq!(
            restore_into(&mut client, &done.file, &schema).unwrap(),
            (3, 3)
        );
        assert_eq!(left(&mut client), all);
        assert_eq!(
            restore_into(&mut client, &done.file, &schema).unwrap(),
            (0, 3)
        );
        other(&done.file).unwrap();
        assert!(restore_into(&mut client, &done.file, &schema).is_err());
        crate::state::Store::drop_schema(&url, &schema).unwrap();
    }
}
