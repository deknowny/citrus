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

use crate::error::{Context as _, Result, bail, ensure};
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
        (crate::hex::encode(self.digest.finalize()), self.rows)
    }
}

/// Whether the agent is leaving.
type Halted<'a> = &'a dyn Fn() -> bool;
/// Sees the file before it is read back (tests spoil it there).
type Written<'a> = &'a dyn Fn(&Path) -> Result<()>;

fn go_on(halted: Halted) -> Result<()> {
    ensure!(!halted(), "stopped before its end");
    Ok(())
}

fn pump(from: &mut dyn Read, to: &mut dyn Write, halted: Halted) -> Result<(String, u64)> {
    let mut sum = Sum::default();
    let mut buffer = vec![0; 1 << 20];
    loop {
        go_on(halted)?;
        let read = from.read(&mut buffer)?;
        if read == 0 {
            return Ok(sum.close());
        }
        sum.add(&buffer[..read]);
        to.write_all(&buffer[..read])?;
    }
}

fn compress(from: &mut dyn Read, path: &Path, halted: Halted) -> Result<(String, u64)> {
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
    let written = pump(from, &mut input, halted);
    drop(input);
    let status = gzip.wait()?;
    let written = written?;
    ensure!(status.success(), "gzip exited with {status}");
    File::open(path)?.sync_all()?;
    Ok(written)
}

/// Decompress `path` (its name says `.xz` or gzip) into `to`.
fn read_back(path: &Path, to: &mut dyn Write, halted: Halted) -> Result<(String, u64)> {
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
    let read = pump(&mut output, to, halted);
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

#[derive(Debug, Default)]
pub struct Pass {
    pub done: Vec<Archived>,
    /// What went wrong, a line per repository; the others were still served.
    pub failed: Vec<String>,
}

/// Archive and remove the evidence of every repository older than `keep` says.
pub fn archive_all(keep: &Keep, halted: Halted) -> Result<Pass> {
    let mut pass = Pass::default();
    let url = crate::state::database_url()?;
    for schema in schemas(&mut crate::pool::connect(&url)?)? {
        if halted() {
            break;
        }
        let job = Job {
            schema: &schema,
            cut: now().saturating_sub(keep.days * DAY) as i64,
            dir: &keep.dir,
            written: &|_| Ok(()),
            halted,
        };
        // A connection each: an error may have broken the last one.
        match crate::pool::connect(&url).and_then(|mut client| job.run(&mut client)) {
            Ok(done) => pass.done.extend(done),
            Err(error) => pass.failed.push(format!("{schema}: {error:#}")),
        }
    }
    Ok(pass)
}

struct Job<'a> {
    schema: &'a str,
    /// Seconds since the epoch: what is older goes.
    cut: i64,
    dir: &'a Path,
    written: Written<'a>,
    halted: Halted<'a>,
}

impl Job<'_> {
    fn run(&self, client: &mut Client) -> Result<Option<Archived>> {
        check_schema(self.schema)?;
        let lock = format!("{}.evidence archive", self.schema);
        let alone: bool = client
            .query_one("select pg_try_advisory_lock(hashtext($1))", &[&lock])?
            .get(0);
        ensure!(alone, "another process archives it now");
        let done = self.run_locked(client);
        let unlocked = client.execute("select pg_advisory_unlock(hashtext($1))", &[&lock]);
        let done = done?;
        unlocked?;
        Ok(done)
    }

    fn run_locked(&self, client: &mut Client) -> Result<Option<Archived>> {
        let (schema, dir) = (self.schema, self.dir);
        crate::repo::private_dir(dir)?;
        remove_stale_parts(dir, schema)?;
        let name = format!("{schema}-{}", crate::report::compact_utc(now()));
        let part = dir.join(format!("{name}.{}.part", std::process::id()));
        let file = dir.join(format!("{name}.copy.gz"));
        let rows = match self.keep_file(client, &part, &file) {
            Ok(Some(rows)) => rows,
            Ok(None) => return Ok(None),
            Err(error) => {
                let _ = fs::remove_file(&part);
                return Err(error);
            }
        };
        // From the first statement on the file stays: one whose answer was lost may have
        // removed its rows.
        self.remove(client).with_context(|| {
            format!(
                "not all of the {rows} rows are removed, all are in {}",
                file.display()
            )
        })?;
        // Later evidence takes the freed pages.
        client
            .batch_execute(&format!("vacuum (analyze) {schema}.evidence"))
            .with_context(|| format!("{rows} rows are in {}; vacuum", file.display()))?;
        Ok(Some(Archived {
            schema: schema.to_owned(),
            file,
            rows,
        }))
    }

    /// The checked file under its own name, with its checksum beside it.
    fn keep_file(&self, client: &mut Client, part: &Path, file: &Path) -> Result<Option<u64>> {
        let bytes: i64 = client
            .query_one(
                "select pg_total_relation_size($1::text::regclass)",
                &[&format!("{}.evidence", self.schema)],
            )?
            .get(0);
        // Compressed it is much smaller than the table; the margin is for the others.
        let need = bytes as u64 + (2 << 30);
        if let Some(free) = crate::disk::free_bytes(self.dir) {
            ensure!(
                free >= need,
                "{:.1} GiB free for {}, the archive waits for {:.1}",
                free as f64 / (1_u64 << 30) as f64,
                self.dir.display(),
                need as f64 / (1_u64 << 30) as f64
            );
        }
        let Some((digest, rows)) = self.save(client, part)? else {
            return Ok(None);
        };
        // Never over another archive, whoever writes one of the same name meanwhile.
        let sum = file.with_extension("sha");
        let mut text = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&sum)
            .with_context(|| format!("create {}", sum.display()))?;
        writeln!(text, "{digest} {rows} {} {}", self.cut, self.schema)?;
        text.sync_all()?;
        fs::hard_link(part, file).with_context(|| format!("create {}", file.display()))?;
        fs::remove_file(part)?;
        File::open(self.dir)?.sync_all()?;
        Ok(Some(rows))
    }

    /// Remove what the file has: a row proven again meanwhile has another `created`.
    fn remove(&self, client: &mut Client) -> Result<()> {
        let remove = format!(
            "with part as (
                 delete from evidence_old where ctid = any(array(select ctid from evidence_old limit {PART}))
                 returning target, kind, key, created)
             delete from {}.evidence e using part p
             where e.target = p.target and e.kind = p.kind and e.key = p.key and e.created = p.created",
            self.schema
        );
        while client
            .query_one("select exists (select 1 from evidence_old)", &[])?
            .get(0)
        {
            go_on(self.halted)?;
            client.execute(remove.as_str(), &[])?;
            std::thread::sleep(Duration::from_millis(20));
        }
        client.batch_execute("drop table evidence_old")?;
        Ok(())
    }

    /// Write the rows older than `cut` to `path` and read them back. Their keys stay in the
    /// session's table `evidence_old`. `None`: there are none.
    fn save(&self, client: &mut Client, path: &Path) -> Result<Option<(String, u64)>> {
        let (schema, cut) = (self.schema, self.cut);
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
            compress(&mut reader, path, self.halted)?
        };
        tx.commit()?;
        (self.written)(path)?;
        let back = read_back(path, &mut std::io::sink(), self.halted)?;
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
}

/// Files a killed process left unfinished.
fn remove_stale_parts(dir: &Path, schema: &str) -> Result<()> {
    for entry in fs::read_dir(dir)?.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let old = entry
            .metadata()
            .and_then(|meta| meta.modified())
            .ok()
            .and_then(|at| at.elapsed().ok())
            .is_some_and(|age| age > Duration::from_secs(DAY));
        if old && name.ends_with(".part") && schema_in_name(&name) == Some(schema) {
            fs::remove_file(entry.path())?;
        }
    }
    Ok(())
}

/// `<schema>-<UTC>...`: a schema has no hyphen, the time has one.
fn schema_in_name(name: &str) -> Option<&str> {
    name.split_once('-')
        .map(|(schema, _)| schema)
        .filter(|schema| schema.starts_with("citrus_") && check_schema(schema).is_ok())
}

/// Put an archive's rows back; those the table has stay as they are. Gives the rows put
/// back and the rows of the file.
pub fn restore(file: &Path, into: Option<&str>) -> Result<(u64, u64)> {
    let schema = match into {
        Some(schema) => schema.to_owned(),
        None => file
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(schema_in_name)
            .map(str::to_owned)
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
    // After the cutoff; a file made by hand may not say it.
    if let Some(own) = words.nth(1) {
        ensure!(
            own == schema,
            "{} is of {own}, not of {schema}",
            file.display()
        );
    }
    let mut tx = client.transaction()?;
    tx.batch_execute(&format!(
        "create temp table evidence_back (like {schema}.evidence) on commit drop"
    ))?;
    let read = {
        let mut writer = tx.copy_in(&format!("copy evidence_back ({COLUMNS}) from stdin"))?;
        let read = read_back(file, &mut writer, &|| false)?;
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

/// The agent's pass, once a day; it asks every hour. A failed one is not repeated sooner:
/// each may write a whole archive.
pub fn daily(halted: Halted) -> Result<Pass> {
    let Some(keep) = Keep::load()? else {
        return Ok(Pass::default());
    };
    let mark = keep.dir.join("last-pass");
    let recent = fs::metadata(&mark)
        .and_then(|meta| meta.modified())
        .ok()
        .and_then(|at| at.elapsed().ok())
        .is_some_and(|age| age < Duration::from_secs(DAY));
    if recent {
        return Ok(Pass::default());
    }
    crate::repo::private_dir(&keep.dir)?;
    fs::write(&mark, format!("{}\n", crate::report::compact_utc(now())))?;
    archive_all(&keep, halted)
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

    fn job<'a>(
        schema: &'a str,
        dir: &'a Path,
        written: Written<'a>,
        halted: Halted<'a>,
    ) -> Job<'a> {
        Job {
            schema,
            cut: 1000,
            dir,
            written,
            halted,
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
        let dir = crate::tempfile::tempdir().unwrap();
        let files = || fs::read_dir(dir.path()).unwrap().count();
        let never: Halted = &|| false;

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
        let spoilers: [Written; 2] = [&other, &cut_short];
        for spoil in spoilers {
            let refused = job(&schema, dir.path(), spoil, never).run(&mut client);
            assert!(refused.is_err(), "{refused:?}");
            assert_eq!(left(&mut client), all);
            assert_eq!(files(), 0);
        }

        // The agent leaves when the file is ready: no row is gone, so the file is not kept.
        let read = std::cell::Cell::new(false);
        let mark_read = |_: &Path| -> Result<()> {
            read.set(true);
            Ok(())
        };
        let leaving = || read.get();
        assert!(
            job(&schema, dir.path(), &mark_read, &leaving)
                .run(&mut client)
                .is_err()
        );
        assert_eq!(left(&mut client), all);
        assert_eq!(files(), 0);

        // Another session holds the turn.
        let mut other_client = crate::pool::connect(&url).unwrap();
        let lock = format!("{schema}.evidence archive");
        other_client
            .execute("select pg_advisory_lock(hashtext($1))", &[&lock])
            .unwrap();
        let fine: Written = &|_| Ok(());
        let busy = job(&schema, dir.path(), fine, never)
            .run(&mut client)
            .unwrap_err();
        assert!(busy.to_string().contains("another process"), "{busy:#}");
        drop(other_client);
        // The server ends that session a moment later.
        let done = (0..50)
            .find_map(|_| {
                let done = job(&schema, dir.path(), fine, never).run(&mut client);
                if done.is_err() {
                    std::thread::sleep(Duration::from_millis(100));
                }
                done.ok()
            })
            .unwrap()
            .unwrap();
        assert_eq!(done.rows, 3);
        let name = done.file.file_name().unwrap().to_str().unwrap();
        assert_eq!(schema_in_name(name), Some(schema.as_str()));
        assert_eq!(
            left(&mut client),
            ["often inputs new", "still inputs one", "still snapshot two"]
        );
        assert_eq!(
            job(&schema, dir.path(), fine, never)
                .run(&mut client)
                .unwrap(),
            None
        );

        assert_eq!(
            restore_into(&mut client, &done.file, &schema).unwrap(),
            (3, 3)
        );
        assert_eq!(left(&mut client), all);
        assert_eq!(
            restore_into(&mut client, &done.file, &schema).unwrap(),
            (0, 3)
        );
        let foreign = restore_into(&mut client, &done.file, "citrus_other").unwrap_err();
        assert!(foreign.to_string().contains("not of citrus_other"));
        other(&done.file).unwrap();
        assert!(restore_into(&mut client, &done.file, &schema).is_err());

        // More than one part, and a row proven again after the file was written.
        client
            .batch_execute(&format!(
                "insert into {schema}.evidence
                 select 'many', 'inputs', n::text, 'passed', 'r-2', n, '' from generate_series(1, 1200) n"
            ))
            .unwrap();
        let again = |_: &Path| -> Result<()> {
            crate::pool::connect(&url)?.execute(
                &format!("update {schema}.evidence set created = 9000 where target = 'many' and key = '7'"),
                &[],
            )?;
            Ok(())
        };
        let many_dir = dir.path().join("many");
        let many = Job {
            cut: 1100,
            ..job(&schema, &many_dir, &again, never)
        };
        assert_eq!(many.run(&mut client).unwrap().unwrap().rows, 1099 + 3);
        let many: Vec<String> = client
            .query(
                &format!("select key from {schema}.evidence where target = 'many' order by created desc limit 2"),
                &[],
            )
            .unwrap()
            .iter()
            .map(|row| row.get(0))
            .collect();
        assert_eq!(many, ["7", "1200"]);
        let count: i64 = client
            .query_one(
                &format!("select count(*) from {schema}.evidence where target = 'many'"),
                &[],
            )
            .unwrap()
            .get(0);
        assert_eq!(count, 1 + 101);
        crate::state::Store::drop_schema(&url, &schema).unwrap();
    }
}
