//! A fixed output contract for the Element Duel recipe. Input files remain
//! private to the sandbox and the worker still has no pool credentials.
use super::*;
use std::io::Read;
use std::os::unix::fs::OpenOptionsExt;

pub(super) const TARGET: &str = "game.godot-render";
const FILES: [(&str, u64); 3] = [
    ("c-woodcut-cast.png", 8 << 20),
    ("c-woodcut-impact.png", 8 << 20),
    ("c-woodcut.mp4", 48 << 20),
];

pub(super) fn create(work: &Path) -> Result<[fs::File; 3]> {
    let open = |name| {
        fs::OpenOptions::new()
            .mode(0o600)
            .read(true)
            .write(true)
            .create_new(true)
            .open(work.join(name))
    };
    Ok([open(FILES[0].0)?, open(FILES[1].0)?, open(FILES[2].0)?])
}

pub(super) fn finish(
    c: &mut Client,
    job: &Job,
    start: Instant,
    files: [fs::File; 3],
) -> Result<()> {
    // The broker opened these descriptors before launching the recipe.
    // A replacement symlink, FIFO or directory cannot redirect the reads.
    let decode = |index: usize, file: fs::File| -> Result<Vec<u8>> {
        let (_, limit) = FILES[index];
        let mut data = Vec::new();
        file.take(limit + 1).read_to_end(&mut data)?;
        ensure!(data.len() as u64 <= limit, "Godot output exceeds its limit");
        let valid = if index < 2 {
            data.starts_with(b"\x89PNG\r\n\x1a\n")
        } else {
            data.get(4..8) == Some(b"ftyp")
        };
        ensure!(valid, "missing or invalid Godot output");
        Ok(data)
    };
    let [cast, impact, video] = files;
    let cast = decode(0, cast)?;
    let impact = decode(1, impact)?;
    let video = decode(2, video)?;
    ensure!(
        probe(1).is_some_and(|budget| budget > 0),
        "render preempted"
    );
    ensure!(
        c.query_one(
            "select borrowed.finish_render($1,$2,$3,$4,$5)",
            &[
                &job.ticket,
                &start.elapsed().as_secs_f32(),
                &cast,
                &impact,
                &video
            ],
        )?
        .get::<_, bool>(0),
        "render lease expired before upload"
    );
    Ok(())
}
