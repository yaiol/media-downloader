//! The last step of a download: a Suno id goes into the `YAIOL_AIID` tag, and the page address into `COMMENT`. Each is its own
//! setting. With both on, the comment is replaced only after the id has been moved; with the id setting off, the address replaces
//! whatever the comment held, an id included. The address can also go into a tag of its own (`UrlTag`), a third setting that
//! leaves the comment alone. A format the tag library does not handle (mkv, webm...) has its comment
//! written by ffmpeg (`remux`).
//!
//! A SoundCloud file made with Suno carries `made with suno; created=...; id=<uuid>` in its own `COMMENT`, and the owner's workflow keeps that
//! id in a dedicated `YAIOL_AIID=suno:<uuid>` field instead (the comment then holds the page address, as with any other file). yt-dlp cannot do the move: it overwrites the comment
//! with the page address while it tags, and it never reads what the file already holds. So yt-dlp is told to leave the comment alone (see
//! `runner::Tags::args`) and this runs on the finished file:
//!
//! - the comment holds a Suno id: `YAIOL_AIID` is written, read back, and only then is the comment replaced by the page address;
//! - it does not: the comment becomes the page address, which is what yt-dlp would have written itself.
//!
//! One tag library (`lofty`) writes all three formats the audio presets make, and each one's own custom-field form: a `TXXX` frame in an
//! mp3, the free-form `----` atom in an m4a (the form Mp3tag reads; ffmpeg cannot write it), a Vorbis comment in an opus.

use lofty::{
    config::{ParseOptions, WriteOptions},
    file::AudioFile,
    id3::v2::{ExtendedTextFrame, Frame, FrameId, Id3v2Tag, Id3v2Version},
    mp4::{Atom, AtomData, AtomIdent, Ilst, Mp4File},
    mpeg::MpegFile,
    ogg::{OpusFile, tag::VorbisComments},
    tag::Accessor,
    TextEncoding,
};
use std::path::Path;

/// The tag's name. Never changes: the workspace's library and its tools all look for exactly this.
const TAG: &str = "YAIOL_AIID";

/// The name of the tag that holds the page address, as the user picked it. Saved in the settings by these names.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum UrlTag {
    /// The name yt-dlp writes too.
    #[default]
    #[serde(rename = "PURL")]
    Purl,
    #[serde(rename = "YAIOL_URL")]
    YaiolUrl,
}

impl UrlTag {
    pub const ALL: [UrlTag; 2] = [UrlTag::Purl, UrlTag::YaiolUrl];

    pub fn name(self) -> &'static str {
        match self {
            UrlTag::Purl => "PURL",
            UrlTag::YaiolUrl => "YAIOL_URL",
        }
    }
}

/// What a finished file is to be given.
#[derive(Clone, Copy, Debug, Default)]
pub struct Marks<'a> {
    /// The address that becomes the comment.
    pub comment: Option<&'a str>,
    /// The tag of its own and the address it holds.
    pub url_tag: Option<(UrlTag, &'a str)>,
    /// Copy a Suno id from the comment into `YAIOL_AIID`.
    pub move_id: bool,
}

/// What was done to a file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// The Suno id moved into `YAIOL_AIID` and the comment became the page address.
    IdMoved(String),
    /// No Suno id: the comment is the page address.
    CommentSet,
    /// The file already has a `YAIOL_AIID`, is not a format handled here, or there was nothing to do: left exactly as it is.
    Untouched,
}

/// The first Suno song id in a comment: `id=` followed by a UUID (`made with suno; created=...; id=95319479-...`).
pub fn suno_id(comment: &str) -> Option<String> {
    let bytes = comment.as_bytes();
    let mut from = 0;
    while let Some(at) = comment[from..].find("id=") {
        let start = from + at;
        from = start + 3;
        // `id=` must start a word: `uuid=` or `valid=` are something else.
        if start > 0 && bytes[start - 1].is_ascii_alphanumeric() {
            continue;
        }
        if let Some(candidate) = comment.get(from..from + 36).filter(|c| is_uuid(c)) {
            return Some(candidate.to_lowercase());
        }
    }
    None
}

fn is_uuid(s: &str) -> bool {
    s.len() == 36 && s.char_indices().all(|(i, c)| if matches!(i, 8 | 13 | 18 | 23) { c == '-' } else { c.is_ascii_hexdigit() })
}

/// The three tag types, seen through the few fields this step needs.
trait Fields {
    fn comment_text(&self) -> Option<String>;
    fn set_comment_text(&mut self, text: &str);
    fn clear_comment(&mut self);
    /// A field of our own naming, whatever the case it was written in.
    fn custom(&self, name: &str) -> Option<String>;
    fn set_custom(&mut self, name: &str, value: &str);
}

impl Fields for Id3v2Tag {
    // A comment is a `COMM` frame of any description, or a custom `comment` text frame (what ffmpeg writes for the field): both are read,
    // and both are removed when the comment is replaced or emptied, so no second copy of an id is left behind.
    fn comment_text(&self) -> Option<String> {
        self.iter().find_map(|f| match f {
            Frame::Comment(c) if !c.content.is_empty() => Some(c.content.to_string()),
            Frame::UserText(t) if t.description.eq_ignore_ascii_case("comment") && !t.content.is_empty() => Some(t.content.to_string()),
            _ => None,
        })
    }
    fn set_comment_text(&mut self, text: &str) {
        self.clear_comment();
        self.set_comment(text.to_owned());
    }
    fn clear_comment(&mut self) {
        let _ = self.remove(&FrameId::Valid("COMM".into())).count();
        let spellings: Vec<String> = self
            .iter()
            .filter_map(|f| match f {
                Frame::UserText(t) if t.description.eq_ignore_ascii_case("comment") => Some(t.description.to_string()),
                _ => None,
            })
            .collect();
        for s in spellings {
            let _ = self.remove_user_text(&s);
        }
    }
    fn custom(&self, name: &str) -> Option<String> {
        self.iter().find_map(|f| match f {
            Frame::UserText(t) if t.description.eq_ignore_ascii_case(name) => Some(t.content.to_string()),
            _ => None,
        })
    }
    fn set_custom(&mut self, name: &str, value: &str) {
        let spellings: Vec<String> = self
            .iter()
            .filter_map(|f| match f {
                Frame::UserText(t) if t.description.eq_ignore_ascii_case(name) => Some(t.description.to_string()),
                _ => None,
            })
            .collect();
        for s in spellings {
            let _ = self.remove_user_text(&s);
        }
        // UTF-16 is what ID3v2.3, which ffmpeg writes by default, can hold; v2.4 files read it all the same.
        self.insert(Frame::UserText(ExtendedTextFrame::new(TextEncoding::UTF16, name.to_owned(), value.to_owned())));
    }
}

fn freeform(name: &str) -> AtomIdent<'static> {
    AtomIdent::Freeform { mean: "com.apple.iTunes".into(), name: name.to_owned().into() }
}

impl Fields for Ilst {
    fn comment_text(&self) -> Option<String> {
        self.comment().map(|c| c.into_owned())
    }
    fn set_comment_text(&mut self, text: &str) {
        self.set_comment(text.to_owned());
    }
    fn clear_comment(&mut self) {
        self.remove_comment();
    }
    fn custom(&self, name: &str) -> Option<String> {
        self.get(&freeform(name)).and_then(|a| a.data().find_map(|d| if let AtomData::UTF8(s) = d { Some(s.clone()) } else { None }))
    }
    fn set_custom(&mut self, name: &str, value: &str) {
        let _ = self.remove(&freeform(name));
        self.insert(Atom::new(freeform(name), AtomData::UTF8(value.to_owned())));
    }
}

/// Every spelling of `name` the tag holds: Vorbis names are case-insensitive and ffmpeg writes some of them in lower case.
fn spellings(vc: &VorbisComments, name: &str) -> Vec<String> {
    let mut seen: Vec<String> = Vec::new();
    for (k, _) in vc.items() {
        if k.eq_ignore_ascii_case(name) && !seen.iter().any(|s| s == k) {
            seen.push(k.to_owned());
        }
    }
    seen
}

fn forget(vc: &mut VorbisComments, name: &str) {
    for k in spellings(vc, name) {
        let _ = vc.remove(&k).count();
    }
}

impl Fields for VorbisComments {
    fn comment_text(&self) -> Option<String> {
        // ffmpeg writes the field `comment` of an opus as `DESCRIPTION` (Vorbis has no comment field); a tag editor writes `COMMENT`.
        let find = |name: &str| self.items().find(|(k, v)| k.eq_ignore_ascii_case(name) && !v.is_empty()).map(|(_, v)| v.to_owned());
        find("COMMENT").or_else(|| find("DESCRIPTION"))
    }
    fn set_comment_text(&mut self, text: &str) {
        self.clear_comment();
        self.push("DESCRIPTION".to_owned(), text.to_owned());
    }
    fn clear_comment(&mut self) {
        forget(self, "comment");
        forget(self, "description");
    }
    fn custom(&self, name: &str) -> Option<String> {
        self.items().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.to_owned())
    }
    fn set_custom(&mut self, name: &str, value: &str) {
        forget(self, name);
        self.push(name.to_owned(), value.to_owned());
    }
}

/// Open `path`, hand its tag to `edit`, save when `save` is true. `None` when the file is not a format handled here.
fn with_tags<R>(path: &Path, save: bool, edit: impl FnOnce(&mut dyn Fields) -> R) -> Result<Option<R>, String> {
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("").to_lowercase();
    let parse = ParseOptions::new();
    let io = |e: std::io::Error| format!("cannot open the file: {e}");
    let bad = |e: &dyn std::fmt::Display| format!("the tags could not be handled: {e}");
    let open = || std::fs::File::open(path).map_err(io);
    match ext.as_str() {
        "mp3" => {
            let mut file = MpegFile::read_from(&mut open()?, parse).map_err(|e| bad(&e))?;
            let mut tag = file.id3v2_mut().map(std::mem::take).unwrap_or_default();
            let v23 = tag.original_version() == Id3v2Version::V3;
            let r = edit(&mut tag);
            if save {
                file.set_id3v2(tag);
                file.save_to_path(path, WriteOptions::new().use_id3v23(v23)).map_err(|e| bad(&e))?;
            }
            Ok(Some(r))
        }
        "m4a" | "mp4" => {
            let mut file = Mp4File::read_from(&mut open()?, parse).map_err(|e| bad(&e))?;
            let mut ilst = file.ilst_mut().map(std::mem::take).unwrap_or_default();
            let r = edit(&mut ilst);
            if save {
                file.set_ilst(ilst);
                file.save_to_path(path, WriteOptions::new()).map_err(|e| bad(&e))?;
            }
            Ok(Some(r))
        }
        "opus" => {
            let mut file = OpusFile::read_from(&mut open()?, parse).map_err(|e| bad(&e))?;
            let r = edit(file.vorbis_comments_mut());
            if save {
                file.save_to_path(path, WriteOptions::new()).map_err(|e| bad(&e))?;
            }
            Ok(Some(r))
        }
        _ => Ok(None),
    }
}

/// Does the tag library handle this file's format? The others go through `remux`.
pub fn handles(path: &Path) -> bool {
    path.extension().and_then(|e| e.to_str()).is_some_and(|e| ["mp3", "m4a", "mp4", "opus"].iter().any(|k| e.eq_ignore_ascii_case(k)))
}

/// Write tags into a file the tag library does not handle: ffmpeg copies every stream, untouched, into a new file in `work` (the
/// download's working folder, so it is not seen among the user's files), which then takes the file's place.
pub fn remux(ffmpeg: &Path, path: &Path, tags: &[(&str, &str)], work: &Path) -> Result<(), String> {
    let name = path.file_name().ok_or("no file name")?;
    let io = |e: std::io::Error| format!("the tags could not be written: {e}");
    std::fs::create_dir_all(work).map_err(io)?;
    let mut tmp_name = std::ffi::OsString::from("tags-");
    tmp_name.push(name);
    let tmp = work.join(tmp_name);
    let mut command = crate::ffmpeg::command(ffmpeg);
    command.args(["-y", "-loglevel", "error", "-i"]).arg(path).args(["-map", "0", "-c", "copy"]);
    for (key, value) in tags {
        command.arg("-metadata").arg(format!("{key}={value}"));
    }
    let out = command.arg(&tmp).output().map_err(io)?;
    if !out.status.success() {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("ffmpeg could not write the tags: {}", String::from_utf8_lossy(&out.stderr).trim()));
    }
    // A rename where both are on one disk; a copy where they are not.
    if std::fs::rename(&tmp, path).is_err() {
        let copied = std::fs::copy(&tmp, path).map_err(io);
        let _ = std::fs::remove_file(&tmp);
        copied?;
    }
    Ok(())
}

/// Finish one downloaded file: give it its `marks`.
///
/// The order is the workspace's own rule for the id: write `YAIOL_AIID`, read it back from the file, and only then replace the comment, so
/// a failed write never costs the id.
pub fn finish(path: &Path, marks: Marks) -> Result<Outcome, String> {
    let Some((already, comment)) = with_tags(path, false, |t| (t.custom(TAG).is_some(), t.comment_text()))? else {
        return Ok(Outcome::Untouched);
    };
    let mut outcome = Outcome::Untouched;
    // A file that already has its `YAIOL_AIID` was handled before (a download that found the file there): its comment was settled then.
    if !already {
        if let Some(id) = comment.as_deref().and_then(suno_id).filter(|_| marks.move_id) {
            let value = format!("suno:{id}");
            with_tags(path, true, |t| t.set_custom(TAG, &value))?;
            let back = with_tags(path, false, |t| t.custom(TAG))?.flatten();
            if back.as_deref() != Some(value.as_str()) {
                return Err(format!("YAIOL_AIID could not be read back from the file (wrote {value}); the comment was kept"));
            }
            outcome = Outcome::IdMoved(id);
        }
        if let Some(url) = marks.comment {
            with_tags(path, true, |t| t.set_comment_text(url))?;
            if outcome == Outcome::Untouched {
                outcome = Outcome::CommentSet;
            }
        }
    }
    if let Some((tag, url)) = marks.url_tag {
        with_tags(path, true, |t| t.set_custom(tag.name(), url))?;
    }
    Ok(outcome)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_suno_id_is_found_in_the_comment_and_nothing_else_is() {
        let c = "made with suno; created=2026-09-01T10:00:00.000Z; id=95319479-AAAA-4bcd-8e12-0123456789ab";
        assert_eq!(suno_id(c).as_deref(), Some("95319479-aaaa-4bcd-8e12-0123456789ab"), "lower case, as the library keeps it");
        assert_eq!(suno_id("uuid=95319479-aaaa-4bcd-8e12-0123456789ab"), None, "`id=` must start a word");
        assert_eq!(suno_id("id=not-a-uuid"), None);
        assert_eq!(suno_id("https://soundcloud.com/a/b"), None);
        assert_eq!(suno_id(""), None);
    }

    /// Needs `MDLD_FFMPEG_DIR` (a folder holding ffmpeg), like the real-clip test: makes one real file per format.
    #[test]
    #[ignore = "needs ffmpeg"]
    fn the_id_moves_in_every_format_and_any_other_comment_becomes_the_address() {
        let dir = std::env::temp_dir().join(format!("mdld-aiid-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let ffmpeg = crate::ffmpeg::locate(Some(Path::new(&std::env::var("MDLD_FFMPEG_DIR").expect("MDLD_FFMPEG_DIR")))).expect("ffmpeg in MDLD_FFMPEG_DIR");
        let suno = "made with suno; created=2026-09-01T10:00:00.000Z; id=95319479-aaaa-4bcd-8e12-0123456789ab";
        let make = |name: &str, codec: &[&str], comment: &str| -> std::path::PathBuf {
            let out = dir.join(name);
            let ok = crate::ffmpeg::command(&ffmpeg)
                .args(["-y", "-loglevel", "error", "-f", "lavfi", "-i", "anullsrc=r=44100:cl=mono", "-t", "1"])
                .args(codec)
                .args(["-metadata", "title=T", "-metadata", &format!("comment={comment}")])
                .arg(&out)
                .status()
                .unwrap()
                .success();
            assert!(ok, "ffmpeg made {name}");
            out
        };
        for (name, codec) in [("a.mp3", ["-c:a", "libmp3lame"]), ("a.m4a", ["-c:a", "aac"]), ("a.opus", ["-c:a", "libopus"])] {
            let f = make(name, &codec, suno);
            assert_eq!(finish(&f, Marks { comment: Some("https://example.test/p"), url_tag: None, move_id: true }).unwrap(), Outcome::IdMoved("95319479-aaaa-4bcd-8e12-0123456789ab".to_owned()), "{name}");
            let (aiid, comment, title) = with_tags(&f, false, |t| (t.custom(TAG), t.comment_text(), ())).unwrap().map(|(a, c, _)| (a, c, ())).unwrap();
            assert_eq!(aiid.as_deref(), Some("suno:95319479-aaaa-4bcd-8e12-0123456789ab"), "{name}");
            assert_eq!(comment.as_deref(), Some("https://example.test/p"), "{name}: the comment is the page address");
            let _ = title;
            assert_eq!(finish(&f, Marks { comment: Some("https://example.test/p"), url_tag: None, move_id: true }).unwrap(), Outcome::Untouched, "{name}: a second run leaves it alone");
            let g = make(&format!("b{name}"), &codec, "just words");
            assert_eq!(finish(&g, Marks { comment: Some("https://example.test/p"), url_tag: None, move_id: true }).unwrap(), Outcome::CommentSet, "{name}");
            let comment = with_tags(&g, false, |t| t.comment_text()).unwrap().unwrap();
            assert_eq!(comment.as_deref(), Some("https://example.test/p"), "{name}");
        }
        // The link off: the id still moves, and the comment keeps its words.
        let kept = make("c.m4a", &["-c:a", "aac"], suno);
        assert!(matches!(finish(&kept, Marks { comment: None, url_tag: None, move_id: true }).unwrap(), Outcome::IdMoved(_)));
        assert_eq!(with_tags(&kept, false, |t| t.comment_text()).unwrap().unwrap().as_deref(), Some(suno));
        // The id setting off: nothing moves, and the address replaces the comment.
        let off = make("d.m4a", &["-c:a", "aac"], suno);
        assert_eq!(finish(&off, Marks { comment: Some("https://example.test/p"), url_tag: None, move_id: false }).unwrap(), Outcome::CommentSet);
        assert_eq!(with_tags(&off, false, |t| t.custom(TAG)).unwrap().unwrap(), None);
        // The tag of its own, in every format, under either name, with the comment left alone.
        for (name, codec) in [("e.mp3", ["-c:a", "libmp3lame"]), ("e.m4a", ["-c:a", "aac"]), ("e.opus", ["-c:a", "libopus"])] {
            for tag in UrlTag::ALL {
                let f = make(name, &codec, "just words");
                let marks = Marks { comment: None, url_tag: Some((tag, "https://example.test/own")), move_id: true };
                assert_eq!(finish(&f, marks).unwrap(), Outcome::Untouched, "{name}");
                let (own, comment) = with_tags(&f, false, |t| (t.custom(tag.name()), t.comment_text())).unwrap().unwrap();
                assert_eq!(own.as_deref(), Some("https://example.test/own"), "{name} {}", tag.name());
                assert_eq!(comment.as_deref(), Some("just words"), "{name}");
            }
        }
        // What the tag library does not handle gets its comment from ffmpeg, and keeps its sound.
        let work = dir.join("work");
        for (name, codec) in [("a.webm", ["-c:a", "libopus"]), ("a.mkv", ["-c:a", "aac"])] {
            let f = make(name, &codec, "just words");
            assert!(!handles(&f));
            remux(&ffmpeg, &f, &[("comment", "https://example.test/p?v=1&t=2"), ("YAIOL_URL", "https://example.test/own")], &work).unwrap();
            let said = crate::ffmpeg::command(&ffmpeg).arg("-i").arg(&f).output().unwrap();
            let said = String::from_utf8_lossy(&said.stderr).into_owned();
            assert!(said.contains("https://example.test/p?v=1&t=2") && said.contains("https://example.test/own") && said.contains("Audio:"), "{name}: {said}");
        }
        assert_eq!(std::fs::read_dir(&work).unwrap().count(), 0, "nothing is left in the working folder");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
