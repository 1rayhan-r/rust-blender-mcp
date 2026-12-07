//! File-system rules of renders, shared by the server and the bridge: the
//! temporary names outputs are written under, the frames of an animation,
//! and where free space is measured.

use crate::render::strip_ext;
use std::path::{Path, PathBuf};

/// Marks a file that is still being written. Renders write
/// `<name>.bmcp_part.<ext>` and rename it to `<name>.<ext>` once it is
/// complete, so a final name never holds a half-written image.
pub const PART_TAG: &str = ".bmcp_part";

/// The temporary name of an output: the tag goes before the extension, which
/// Blender needs to pick the format (`dir/Cam.png` -> `dir/Cam.bmcp_part.png`).
pub fn part_path(path: &str) -> String {
    let name_start = path.rfind(['/', '\\']).map_or(0, |i| i + 1);
    match path[name_start..].rfind('.') {
        Some(dot) if dot > 0 => {
            let at = name_start + dot;
            format!("{}{PART_TAG}{}", &path[..at], &path[at..])
        }
        _ => format!("{path}{PART_TAG}"),
    }
}

/// True for the temporary name of an output.
pub fn is_part_name(file_name: &str) -> bool {
    file_name.contains(PART_TAG)
}

/// Whether `file_name` is a temporary file of the output whose files start
/// with `prefix`: the prefix is followed by '.' or '_' (a still and its pass
/// and exposure files), or by a frame number when `frames`.
pub fn is_part_of(file_name: &str, prefix: &str, frames: bool) -> bool {
    if !is_part_name(file_name)
        || file_name.len() <= prefix.len()
        || !file_name.is_char_boundary(prefix.len())
    {
        return false;
    }
    let (head, rest) = file_name.split_at(prefix.len());
    if !head.eq_ignore_ascii_case(prefix) {
        return false;
    }
    let next = rest.chars().next().unwrap_or(' ');
    if frames {
        next.is_ascii_digit() || next == '-'
    } else {
        matches!(next, '.' | '_')
    }
}

/// The directory and file-name prefix of an output as the server reports
/// it: a file (`dir/Cam.png`), a movie or a frame pattern (`dir/Cam_####`).
/// The last value tells that it is a frame pattern.
pub fn output_prefix(output: &str) -> (PathBuf, String, bool) {
    let (path, frames) = match output.strip_suffix("####") {
        Some(p) => (p, true),
        None => (strip_ext(output), false),
    };
    let p = Path::new(path);
    let dir = p
        .parent()
        .filter(|d| !d.as_os_str().is_empty())
        .map_or_else(|| PathBuf::from("."), Path::to_path_buf);
    let name = p
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    (dir, name, frames)
}

/// Removes the temporary files an output left behind (a render that was
/// killed or failed). Returns how many it removed.
pub fn remove_parts(output: &str) -> usize {
    let (dir, prefix, frames) = output_prefix(output);
    if prefix.is_empty() {
        return 0;
    }
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return 0;
    };
    entries
        .flatten()
        .filter(|e| is_part_of(&e.file_name().to_string_lossy(), &prefix, frames))
        .filter(|e| std::fs::remove_file(e.path()).is_ok())
        .count()
}

/// A file being written under its temporary name. `commit` renames it to
/// its final name; dropped before that (an error, a panic), it removes what
/// was written and leaves any older final file alone.
pub struct Part {
    part: PathBuf,
    fin: PathBuf,
    armed: bool,
}

impl Part {
    pub fn new(fin: &Path) -> Self {
        Part {
            part: PathBuf::from(part_path(&fin.to_string_lossy())),
            fin: fin.to_path_buf(),
            armed: true,
        }
    }

    /// The temporary name to write to.
    pub fn path(&self) -> &Path {
        &self.part
    }

    /// Moves the finished file to its final name, replacing an older one.
    pub fn commit(mut self) -> Result<(), String> {
        if std::fs::rename(&self.part, &self.fin).is_err() {
            let _ = std::fs::remove_file(&self.fin);
            std::fs::rename(&self.part, &self.fin)
                .map_err(|e| format!("cannot write {}: {e}", self.fin.display()))?;
        }
        self.armed = false;
        Ok(())
    }
}

impl Drop for Part {
    fn drop(&mut self) {
        if self.armed {
            let _ = std::fs::remove_file(&self.part);
        }
    }
}

/// Extensions a rendered frame can have.
const FRAME_EXTENSIONS: [&str; 6] = [".png", ".jpg", ".jpeg", ".exr", ".tif", ".tiff"];

/// The first frame of an animation among the file names of its directory:
/// `prefix` followed by the frame number and an image extension, with a
/// frame inside `frames` ([start, end, step]) when given. Returns the name.
pub fn first_frame(prefix: &str, names: &[String], frames: Option<[i32; 3]>) -> Option<String> {
    let mut best: Option<(i64, &String)> = None;
    for name in names {
        if is_part_name(name) || name.len() <= prefix.len() || !name.is_char_boundary(prefix.len())
        {
            continue;
        }
        let (head, rest) = name.split_at(prefix.len());
        if !head.eq_ignore_ascii_case(prefix) {
            continue;
        }
        let lower = rest.to_ascii_lowercase();
        let Some(ext) = FRAME_EXTENSIONS.iter().find(|e| lower.ends_with(*e)) else {
            continue;
        };
        let digits = &rest[..rest.len() - ext.len()];
        let numeric = digits.strip_prefix('-').unwrap_or(digits);
        if numeric.len() < 4 || !numeric.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let Ok(n) = digits.parse::<i64>() else {
            continue;
        };
        if let Some([start, end, step]) = frames {
            let (start, end, step) = (i64::from(start), i64::from(end), i64::from(step.max(1)));
            if n < start || n > end || (n - start) % step != 0 {
                continue;
            }
        }
        if best.is_none_or(|(b, _)| n < b) {
            best = Some((n, name));
        }
    }
    best.map(|(_, n)| n.clone())
}

/// The first frame file on disk for a frame pattern (`dir/Cam_####`).
pub fn first_frame_on_disk(output: &str, frames: Option<[i32; 3]>) -> Option<PathBuf> {
    let (dir, prefix, is_pattern) = output_prefix(output);
    if !is_pattern {
        return None;
    }
    let names: Vec<String> = std::fs::read_dir(&dir)
        .ok()?
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    first_frame(&prefix, &names, frames).map(|n| dir.join(n))
}

/// An output path as absolute as it can be made without Blender: a
/// blend-relative path (`//x`) is left for Blender, anything else is joined
/// to the current directory, so that planning and a worker agree on it.
pub fn absolute_output(output: &str) -> String {
    if output.starts_with("//") {
        return output.to_string();
    }
    std::path::absolute(output)
        .map(|p| p.to_string_lossy().replace('\\', "/"))
        .unwrap_or_else(|_| output.to_string())
}

/// The nearest existing ancestor of a path (the path itself when it
/// exists): where free space is measured for an output not yet written.
pub fn existing_ancestor(path: &Path) -> Option<PathBuf> {
    let mut p = std::path::absolute(path).ok()?;
    while !p.exists() {
        if !p.pop() {
            return None;
        }
    }
    Some(p)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn part_names_keep_the_extension_and_are_recognized() {
        assert_eq!(part_path("/o/Cam.png"), "/o/Cam.bmcp_part.png");
        assert_eq!(
            part_path("C:/o.v2/Cam.001.exr"),
            "C:/o.v2/Cam.001.bmcp_part.exr"
        );
        assert_eq!(part_path("/o.dir/Cam"), "/o.dir/Cam.bmcp_part");
        assert_eq!(part_path("/o/.hidden"), "/o/.hidden.bmcp_part");
        assert!(is_part_name("Cam.bmcp_part.png") && !is_part_name("Cam.png"));
        // The part of a still and of its pass and exposure files.
        assert!(is_part_of("Cam.bmcp_part.png", "Cam", false));
        assert!(is_part_of("cam_z.bmcp_part.png", "Cam", false));
        assert!(is_part_of("Cam_ev+1.bmcp_part.jpg", "Cam", false));
        assert!(
            !is_part_of("Camera.bmcp_part.png", "Cam", false),
            "another camera"
        );
        assert!(
            !is_part_of("Cam.png", "Cam", false),
            "a finished file is never a leftover"
        );
        // Frames: the prefix is followed by the frame number.
        assert!(is_part_of("Cam_0001.bmcp_part.png", "Cam_", true));
        assert!(is_part_of("Cam_-001.bmcp_part.png", "Cam_", true));
        assert!(!is_part_of("Cam_z.bmcp_part.png", "Cam_", true));
    }

    #[test]
    fn output_prefixes_of_files_movies_and_frames() {
        let (dir, name, frames) = output_prefix("/out/Cam.png");
        assert_eq!(
            (dir, name.as_str(), frames),
            (PathBuf::from("/out"), "Cam", false)
        );
        let (dir, name, frames) = output_prefix("/out/Cam_####");
        assert_eq!(
            (dir, name.as_str(), frames),
            (PathBuf::from("/out"), "Cam_", true)
        );
        let (dir, name, _) = output_prefix("shot.mp4");
        assert_eq!((dir, name.as_str()), (PathBuf::from("."), "shot"));
    }

    #[test]
    fn leftover_parts_are_removed_and_finished_files_stay() {
        let dir = std::env::temp_dir().join(format!("bmcp_parts_test_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let touch = |n: &str| std::fs::write(dir.join(n), b"x").unwrap();
        for n in [
            "Cam.png",
            "Cam.bmcp_part.png",
            "Cam_z.bmcp_part.png",
            "Other.bmcp_part.png",
            "Seq_0001.png",
            "Seq_0002.bmcp_part.png",
        ] {
            touch(n);
        }
        let still = format!("{}/Cam.png", dir.display());
        assert_eq!(remove_parts(&still), 2);
        assert!(dir.join("Cam.png").is_file() && dir.join("Other.bmcp_part.png").is_file());
        let anim = format!("{}/Seq_####", dir.display());
        assert_eq!(remove_parts(&anim), 1);
        assert!(dir.join("Seq_0001.png").is_file() && !dir.join("Seq_0002.bmcp_part.png").exists());
        assert_eq!(remove_parts("/no/such/dir/Cam.png"), 0);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_first_frame_is_the_lowest_one_in_the_range() {
        let files = names(&[
            "Cam_0003.png",
            "Cam_0001.png",
            "Cam_0002.bmcp_part.png",
            "Cam_0001_z.png",
            "Cam_0002.png",
            "Other_0001.png",
            "Cam_.png",
        ]);
        assert_eq!(
            first_frame("Cam_", &files, None).as_deref(),
            Some("Cam_0001.png")
        );
        // A frame of an older, wider render is outside this one.
        assert_eq!(
            first_frame("Cam_", &files, Some([2, 9, 1])).as_deref(),
            Some("Cam_0002.png")
        );
        assert_eq!(
            first_frame("Cam_", &files, Some([1, 9, 2])).as_deref(),
            Some("Cam_0001.png")
        );
        assert_eq!(first_frame("Cam_", &files, Some([4, 9, 1])), None);
        assert_eq!(
            first_frame("Cam_", &names(&["Cam_0010.EXR", "Cam_0009.exr"]), None).as_deref(),
            Some("Cam_0009.exr")
        );
        assert_eq!(first_frame("Cam_", &names(&["Cam_x.png"]), None), None);
    }

    #[test]
    fn frames_are_found_on_disk() {
        let dir = std::env::temp_dir().join(format!("bmcp_frames_test_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        for n in ["a_0002.png", "a_0003.png"] {
            std::fs::write(dir.join(n), b"x").unwrap();
        }
        let pattern = format!("{}/a_####", dir.display());
        assert_eq!(
            first_frame_on_disk(&pattern, Some([1, 3, 1])),
            Some(dir.join("a_0002.png"))
        );
        assert_eq!(
            first_frame_on_disk(&format!("{}/a.png", dir.display()), None),
            None
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn relative_outputs_become_absolute_and_free_space_has_an_ancestor() {
        let cwd = std::env::current_dir().unwrap();
        let abs = absolute_output("renders/out.png");
        assert!(Path::new(&abs).is_absolute(), "{abs}");
        assert!(
            abs.ends_with("renders/out.png")
                && abs.starts_with(&cwd.to_string_lossy().replace('\\', "/"))
        );
        assert_eq!(absolute_output("//renders/out.png"), "//renders/out.png");
        let already = std::env::temp_dir().join("x.png");
        assert_eq!(
            absolute_output(&already.to_string_lossy()),
            already.to_string_lossy().replace('\\', "/")
        );
        // A missing relative directory still has the current directory above it.
        assert_eq!(
            existing_ancestor(Path::new("no_such_dir_xyz/out.png")),
            Some(std::path::absolute(&cwd).unwrap())
        );
        assert_eq!(existing_ancestor(Path::new("out.png")), Some(cwd));
        let tmp = std::env::temp_dir();
        assert_eq!(
            existing_ancestor(&tmp.join("no_dir_a").join("no_dir_b").join("x.png")),
            Some(tmp)
        );
    }

    #[test]
    fn a_committed_part_replaces_the_final_file_and_leaves_nothing() {
        let dir = std::env::temp_dir().join(format!("bmcp_part_commit_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let fin = dir.join("shot.jpg.PNG");
        std::fs::write(&fin, b"old").unwrap();
        let part = Part::new(&fin);
        assert_eq!(part.path(), dir.join("shot.jpg.bmcp_part.PNG"));
        std::fs::write(part.path(), b"new image").unwrap();
        assert_eq!(
            std::fs::read(&fin).unwrap(),
            b"old",
            "not final until committed"
        );
        part.commit().unwrap();
        assert_eq!(std::fs::read(&fin).unwrap(), b"new image");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_dropped_part_is_removed_and_the_final_file_is_untouched() {
        let dir = std::env::temp_dir().join(format!("bmcp_part_drop_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let fin = dir.join("Cam.exr");
        std::fs::write(&fin, b"finished").unwrap();
        {
            let part = Part::new(&fin);
            std::fs::write(part.path(), b"half").unwrap();
        }
        assert_eq!(std::fs::read(&fin).unwrap(), b"finished");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
