//! The downloads: a queue of jobs, a few running at once, each one a yt-dlp process whose progress is read from its output.
//!
//! The window polls `snapshot`; the engine never calls back.
//!
//! **A failed download asks for a newer yt-dlp** (PLAN-media-downloader.md, decision 5): when a site changes, yt-dlp breaks until it
//! is updated, so a failure is the moment to look. The first failure of a batch runs the `updater` once; if it installed something
//! the failed job (and every job that failed with the old one) is tried once more. A job is retried at most once, and the
//! updater runs at most once per batch, so a link that is truly broken cannot loop and a queue of twenty asks GitHub once.
//!
//! **A video that wants a signed-in visitor is retried with a sign-in** (an age-restricted or members-only video): when a failure says
//! so, the same link is tried again with the cookies file the user picked (`set_cookies_file`), then with `--cookies-from-browser <browser>`
//! for each browser the PC has in turn, the one that worked last first. Only that failure triggers it, and the browsers are off unless the
//! window turned them on (`set_login`), so no browser is touched otherwise.

use crate::{
    browsers::{needs_login, Signin},
    preset::Preset,
    probe::Item,
    relay::{self, Pacer, Proxy},
};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    ffi::OsString,
    io::{BufRead, BufReader},
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Arc, Mutex, MutexGuard, OnceLock},
    time::{Duration, Instant},
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Overwrite {
    /// A file that is already there is left alone (and the job counts as done).
    Skip,
    Replace,
}

#[derive(Clone, Debug)]
pub struct Job {
    pub url: String,
    pub preset: Preset,
    pub folder: PathBuf,
    /// The yt-dlp output template of the file's name inside the folder (`destination::template`).
    pub name: String,
    pub overwrite: Overwrite,
    /// Tag the file (an audio preset only): `None` = leave the tags alone.
    pub tags: Option<Tags>,
    /// Write the page address into the file's comment, video or sound.
    pub link: bool,
    /// Copy a Suno id found in the file's comment into the `YAIOL_AIID` tag.
    pub aiid: bool,
    /// Write the page address into a tag of its own, under this name.
    pub url_tag: Option<crate::aiid::UrlTag>,
    /// How this download reaches the site. The caller leaves it at its default: the runner sets it when the download starts.
    pub net: Net,
}

/// The way a download goes out, which is how the speed limit reaches it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Net {
    /// As yt-dlp finds it.
    #[default]
    Free,
    /// Through the app's speed relay at this address (`relay`), which holds the limit and may change it at any moment.
    Relay(String),
    /// Held by yt-dlp itself to this many bytes per second, fixed for the run: only when there can be no relay.
    Limit(u64),
}

/// What a tagged file is given beyond what yt-dlp itself writes (title, artist, genre, date, cover): the album and the track's place in it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Tags {
    pub album: Option<String>,
    /// The track's number and how many there are.
    pub track: Option<(u32, u32)>,
}

/// A literal as yt-dlp's `--parse-metadata` reads its source: `\` and `:` are escaped, `%` is doubled.
fn parse_literal(s: &str) -> String {
    s.replace('\\', "\\\\").replace(':', "\\:").replace('%', "%%")
}

impl Tags {
    /// The yt-dlp options that tag an audio file. yt-dlp writes the tags itself (`--embed-metadata`), with ONE change: the page address is
    /// emptied, so it writes neither its `purl` tag nor a `comment` over the file's own (the app's own settings write the address) (a SoundCloud file made with Suno
    /// carries its id there). A tag whose source is empty is not written, and the file keeps its own. It happens at the `post_process`
    /// stage, just before the tags are written, so nothing else yt-dlp does is affected. The comment is settled afterwards by
    /// `aiid::finish`, which reads what the file kept. An opus has no comment field: ffmpeg stores the comment as `DESCRIPTION`, the same
    /// field the site's description would be written to, so for an opus the description is emptied too (it would erase the comment).
    /// `opus` is also true when the format is the site's own (`AudioFormat::Best`), because that file may be an opus.
    pub fn args(&self, opus: bool) -> Vec<String> {
        let mut a: Vec<String> = ["--embed-metadata", "--embed-thumbnail"].iter().map(|s| (*s).to_owned()).collect();
        let mut rules = vec!["post_process::(?P<webpage_url>)"];
        if opus {
            rules.push("post_process::(?P<description>)");
        }
        for rule in rules {
            a.push("--parse-metadata".to_owned());
            a.push(rule.to_owned());
        }
        if let Some(album) = self.album.as_deref().filter(|s| !s.trim().is_empty()) {
            a.push("--parse-metadata".to_owned());
            a.push(format!("{}:%(album)s", parse_literal(album)));
        }
        if let Some((n, of)) = self.track {
            a.push("--parse-metadata".to_owned());
            a.push(format!("{n}/{of}:%(meta_track)s"));
        }
        a
    }
}

/// The programs a job needs: yt-dlp, the folder of the ffmpeg it merges the picture and the sound with, and the Deno it reads YouTube with.
#[derive(Clone, Debug)]
pub struct Tools {
    pub ytdlp: PathBuf,
    pub ffmpeg_dir: Option<PathBuf>,
    /// The Deno the app installed: yt-dlp runs YouTube's script with it. Without it a YouTube video may not download.
    pub deno: Option<PathBuf>,
}

/// Which half of a video is coming in, when the site serves the picture and the sound as two files.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Part {
    Video,
    Audio,
}

#[derive(Clone, Debug, PartialEq, Default)]
pub struct Progress {
    /// `None` when the file holds both, or the site does not say.
    pub part: Option<Part>,
    /// 0..=1 of the file being fetched now (a video and its sound are two files, so it starts again once).
    pub fraction: Option<f32>,
    /// Bytes a second.
    pub speed: Option<u64>,
    /// Seconds left.
    pub eta: Option<u64>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum JobStatus {
    Queued,
    Running(Progress),
    /// The file that was written, when yt-dlp said where.
    Done(Option<PathBuf>),
    Failed(String),
    Cancelled,
}

impl JobStatus {
    pub fn is_active(&self) -> bool {
        matches!(self, JobStatus::Queued | JobStatus::Running(_))
    }
}

/// Look for a newer yt-dlp and install it: `Ok(true)` when one was installed, `Ok(false)` when the latest was already there.
pub type Updater = Arc<dyn Fn() -> Result<bool, String> + Send + Sync>;

#[derive(Default)]
struct Shared {
    next_id: u64,
    jobs: HashMap<u64, Job>,
    status: HashMap<u64, JobStatus>,
    order: Vec<u64>,
    queue: VecDeque<u64>,
    /// The workers of each list (`[video, audio]`): each list has its own places.
    workers: [usize; 2],
    /// How many download at once, in EACH list.
    parallel: usize,
    tools: Option<Tools>,
    pids: HashMap<u64, u32>,
    cancelled: HashSet<u64>,
    /// Since when each list (`[video, audio]`) is paused (its downloads frozen); `None` = not paused.
    paused: [Option<std::time::Instant>; 2],
    /// Jobs whose process was thawed after a pause: if one of them then fails, it is started once more.
    thawed: HashSet<u64>,
    /// Jobs whose frozen process was killed because the pause was long: they are started again, not failed.
    restart: HashSet<u64>,
}

impl Shared {
    /// The list a job belongs to: 0 = video, 1 = audio (what its preset makes).
    fn list(&self, id: u64) -> usize {
        usize::from(self.jobs.get(&id).is_some_and(|j| j.preset.is_audio()))
    }

    /// Does this list have a download running or waiting?
    fn active(&self, list: usize) -> bool {
        self.status.iter().any(|(id, st)| st.is_active() && self.list(*id) == list)
    }

    /// Take the places of the workers that can be added to a list now (a free place and a job that may start); the caller starts them.
    fn hire(&mut self, list: usize) -> usize {
        if self.paused[list].is_some() {
            return 0;
        }
        let waiting = self.queue.iter().filter(|id| self.list(**id) == list).count();
        let more = self.parallel.saturating_sub(self.workers[list]).min(waiting);
        self.workers[list] += more;
        more
    }
}

/// A pause longer than this is not thawed: a server drops a connection that sat idle, so the frozen download is killed and started
/// again (yt-dlp carries on from the part of the file it already has).
pub const LONG_PAUSE: std::time::Duration = std::time::Duration::from_secs(10 * 60);

/// The speed of a count of bytes that only grows: what arrived over the last second or so, worked out once a second so that the
/// figure can be read.
#[derive(Default)]
struct Meter {
    since: Option<(Instant, u64)>,
    speed: u64,
}

impl Meter {
    fn read(&mut self, total: u64, now: Instant) -> u64 {
        let Some((then, before)) = self.since else {
            self.since = Some((now, total));
            return 0;
        };
        let spent = now.duration_since(then);
        if spent >= Duration::from_secs(1) {
            self.speed = (total.saturating_sub(before) as f64 / spent.as_secs_f64()) as u64;
            self.since = Some((now, total));
        }
        self.speed
    }
}

#[derive(Default)]
struct Gate {
    /// The updater has run in this batch.
    tried: bool,
    /// How many times it installed something; a job compares it with the number it started under.
    epoch: u64,
}

/// The browsers a sign-in may be borrowed from, and the one that worked last.
#[derive(Default)]
struct Login {
    /// `None` = off: no browser is ever touched.
    browsers: Option<Vec<String>>,
    worked: Option<String>,
    /// A cookies file the user picked; tried before any browser, whether or not the browsers are on.
    file: Option<PathBuf>,
    /// The browser extension that hands over fresh cookies; asked first, when it is there.
    link: Option<Arc<crate::cookie_link::Link>>,
}

#[derive(Clone)]
pub struct Runner {
    shared: Arc<Mutex<Shared>>,
    gate: Arc<Mutex<Gate>>,
    login: Arc<Mutex<Login>>,
    /// The speed all the downloads share, and the relay that keeps them to it (started with the first download; `None` = none).
    pacer: Arc<Pacer>,
    meter: Arc<Mutex<Meter>>,
    relay: Arc<OnceLock<Option<String>>>,
    updater: Updater,
}

enum Failure {
    Cancelled,
    Error(String),
}

/// A site that refuses (403) to be asked about a link while its files are being fetched: SoundCloud. A lookup of one waits for its
/// downloads, and its downloads wait for the lookup; every other site is looked up while downloads run.
pub fn one_at_a_time(url: &str) -> bool {
    url.to_ascii_lowercase().contains("soundcloud.com")
}

/// How many such lookups are asking their site right now. A download does not start while there is one.
static LOOKING: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// A lookup is under way for as long as this lives.
struct Looking;

impl Looking {
    fn begin() -> Looking {
        LOOKING.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Looking
    }
}

impl Drop for Looking {
    fn drop(&mut self) {
        LOOKING.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl Runner {
    pub fn new(updater: Updater) -> Runner {
        Runner { shared: Arc::new(Mutex::new(Shared { parallel: 2, ..Shared::default() })), gate: Arc::new(Mutex::new(Gate::default())), login: Arc::new(Mutex::new(Login::default())), pacer: Arc::default(), meter: Arc::default(), relay: Arc::default(), updater }
    }

    /// The programs, once they are installed (and again after an update); `None` while they are not.
    pub fn set_tools(&self, tools: Option<Tools>) {
        lock(&self.shared).tools = tools;
    }

    pub fn has_tools(&self) -> bool {
        lock(&self.shared).tools.is_some()
    }

    /// The yt-dlp program, once it is installed.
    pub fn ytdlp(&self) -> Option<PathBuf> {
        lock(&self.shared).tools.as_ref().map(|t| t.ytdlp.clone())
    }

    /// Let a download that needs a signed-in visitor borrow the login of one of these browsers (yt-dlp's names, in the order to try);
    /// `None` turns it off.
    pub fn set_login(&self, browsers: Option<Vec<String>>) {
        lock(&self.login).browsers = browsers;
    }

    /// The cookies file the user picked, if any (`None` or a file that is gone = none). Tried before the browsers.
    pub fn set_cookies_file(&self, file: Option<PathBuf>) {
        lock(&self.login).file = file;
    }

    /// The link to the browser extension that hands over fresh cookies (see `cookie_link`).
    pub fn set_cookie_link(&self, link: Arc<crate::cookie_link::Link>) {
        lock(&self.login).link = Some(link);
    }

    /// What the window shows of the browser extension that hands over cookies: off, checking or on.
    pub fn bridge(&self) -> crate::cookie_link::Bridge {
        lock(&self.login).link.as_ref().map_or(crate::cookie_link::Bridge::Off, |l| l.state())
    }

    /// The sign-ins to try for `url`: fresh cookies from the browser extension when it is there (the guard keeps their file for as
    /// long as it lives), then `login_order`.
    fn sign_ins(&self, url: &str) -> (Option<crate::cookie_link::Fresh>, Vec<Signin>) {
        let link = lock(&self.login).link.clone();
        let fresh = link.and_then(|l| l.ask(url));
        let mut order: Vec<Signin> = fresh.iter().map(|f| Signin::File(f.path().to_owned())).collect();
        order.extend(self.login_order());
        (fresh, order)
    }

    /// The sign-ins to try: the cookies file first, then the browsers, the one that worked last first. Empty when there is nothing to try.
    fn login_order(&self) -> Vec<Signin> {
        let l = lock(&self.login);
        let mut order: Vec<Signin> = Vec::new();
        if let Some(file) = l.file.as_ref().filter(|f| f.is_file()) {
            order.push(Signin::File(file.clone()));
        }
        if let Some(list) = &l.browsers {
            let first: Vec<&String> = l.worked.iter().filter(|w| list.contains(w)).collect();
            let rest: Vec<&String> = list.iter().filter(|b| !first.contains(b)).collect();
            order.extend(first.into_iter().chain(rest).map(|b| Signin::Browser(b.clone())));
        }
        order
    }

    fn login_worked(&self, signin: &Signin) {
        if let Signin::Browser(b) = signin {
            lock(&self.login).worked = Some(b.clone());
        }
    }

    /// Look a link up (see `probe::probe`); when the site wants a sign-in, again with each sign-in in turn. One link at a time: several pasted
    /// at once wait for their turn, because a site that is asked for every set together answers 403.
    pub fn lookup(&self, ytdlp: &std::path::Path, url: &str, progress: &crate::probe::Progress) -> Result<Vec<Item>, String> {
        static ONE_AT_A_TIME: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _turn = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
        let _looking = one_at_a_time(url).then(Looking::begin);
        let deno = lock(&self.shared).tools.as_ref().and_then(|t| t.deno.clone());
        progress.start();
        let first = crate::probe::probe(ytdlp, deno.as_deref(), url, None, Some(progress));
        let Err(reason) = &first else { return first };
        if !needs_login(reason) {
            return first;
        }
        let (_fresh, order) = self.sign_ins(url);
        for signin in order {
            if let Ok(items) = crate::probe::probe(ytdlp, deno.as_deref(), url, Some(&signin), Some(progress)) {
                self.login_worked(&signin);
                return Ok(items);
            }
        }
        first
    }

    /// How many download at once. Raised while downloads wait, more start now; lowered, the ones running go on and no other starts
    /// until the count fits.
    pub fn set_parallel(&self, n: usize) {
        lock(&self.shared).parallel = n.max(1);
        self.staff();
    }

    /// Start the workers there is room and work for.
    fn staff(&self) {
        for list in 0..2 {
            let more = lock(&self.shared).hire(list);
            for _ in 0..more {
                let this = self.clone();
                std::thread::spawn(move || this.work(list));
            }
        }
    }

    /// How fast all the downloads may go together, in bytes per second (`None` = no limit). It holds at once, for the downloads
    /// already running too.
    pub fn set_rate(&self, total: Option<u64>) {
        self.pacer.set_rate(total);
    }

    /// How fast the downloads are going together, in bytes per second; `None` when none is running. Counted by the relay, or, where
    /// there is none, added up from what each yt-dlp says of itself. Meant to be asked again and again.
    pub fn speed(&self) -> Option<u64> {
        let said = {
            let s = lock(&self.shared);
            let mut running = s.status.values().filter_map(|st| match st {
                JobStatus::Running(p) => Some(p.speed.unwrap_or(0)),
                _ => None,
            });
            running.next().map(|first| first + running.sum::<u64>())
        };
        let mut meter = lock(&self.meter);
        let Some(said) = said else {
            *meter = Meter::default();
            return None;
        };
        match self.relay.get() {
            Some(Some(_)) => Some(meter.read(self.pacer.moved(), Instant::now())),
            _ => Some(said),
        }
    }

    /// The way the next run of yt-dlp goes out: through the relay, started here the first time. Where there can be none (the computer
    /// uses a proxy the relay cannot speak to, or no port could be opened) yt-dlp is left to hold its equal part of the limit itself.
    fn net(&self) -> Net {
        let relay = self.relay.get_or_init(|| {
            let upstream = match relay::system_proxy() {
                Proxy::None => None,
                Proxy::Through(u) => Some(u),
                Proxy::Other => {
                    crate::log::error("speed relay", "the computer's proxy is not an http one: downloads go out without the relay");
                    return None;
                }
            };
            relay::start(Arc::clone(&self.pacer), upstream).map_err(|e| crate::log::error("speed relay", &e.to_string())).ok()
        });
        if let Some(address) = relay {
            return Net::Relay(address.clone());
        }
        // As many as can run together: the number at once, in each list that is downloading.
        let parallel = {
            let s = lock(&self.shared);
            (s.parallel * (0..2).filter(|&list| s.active(list)).count().max(1)) as u64
        };
        self.pacer.rate().map_or(Net::Free, |total| Net::Limit((total / parallel.max(1)).max(crate::bandwidth::KB)))
    }

    /// Queue a job and start working if a place is free. Returns the job's number.
    pub fn submit(&self, job: Job) -> u64 {
        let id = {
            let mut s = lock(&self.shared);
            s.next_id += 1;
            let id = s.next_id;
            s.jobs.insert(id, job);
            s.status.insert(id, JobStatus::Queued);
            s.order.push(id);
            s.queue.push_back(id);
            id
        };
        self.staff();
        id
    }

    pub fn snapshot(&self) -> Vec<(u64, JobStatus)> {
        let s = lock(&self.shared);
        s.order.iter().filter_map(|id| s.status.get(id).map(|st| (*id, st.clone()))).collect()
    }

    pub fn status(&self, id: u64) -> Option<JobStatus> {
        lock(&self.shared).status.get(&id).cloned()
    }

    /// Stop one job: a queued one never starts, a running one is killed.
    pub fn cancel(&self, id: u64) {
        let pid = {
            let mut s = lock(&self.shared);
            if !s.status.get(&id).is_some_and(JobStatus::is_active) {
                return;
            }
            s.cancelled.insert(id);
            s.queue.retain(|q| *q != id);
            if s.pids.contains_key(&id) {
                s.pids.get(&id).copied()
            } else {
                s.status.insert(id, JobStatus::Cancelled);
                None
            }
        };
        if let Some(pid) = pid {
            kill_tree(pid);
        }
    }

    /// Freeze every download of one list that runs (and keep its waiting ones from starting) until `resume`. The other list is
    /// left alone.
    pub fn pause(&self, audio: bool) {
        {
            let mut s = lock(&self.shared);
            let list = usize::from(audio);
            if s.paused[list].is_some() || !s.active(list) {
                return;
            }
            s.paused[list] = Some(std::time::Instant::now());
            for (id, pid) in &s.pids {
                if s.list(*id) == list {
                    crate::freeze::freeze(*pid);
                }
            }
        }
        self.staff();
    }

    /// Carry on after a pause: the frozen downloads run again, unless the pause was long (see `LONG_PAUSE`): those are started again.
    pub fn resume(&self, audio: bool) {
        self.resume_after(audio, LONG_PAUSE);
    }

    fn resume_after(&self, audio: bool, long: std::time::Duration) {
        let mut s = lock(&self.shared);
        let list = usize::from(audio);
        let Some(since) = s.paused[list].take() else { return };
        let restart = since.elapsed() > long;
        let running: Vec<(u64, u32)> = s.pids.iter().filter(|(id, _)| s.list(**id) == list).map(|(id, pid)| (*id, *pid)).collect();
        for (id, pid) in running {
            if restart {
                // Marked first: the process ending is what the job reads as the cue to start again.
                s.restart.insert(id);
                kill_tree(pid);
            } else {
                crate::freeze::thaw(pid);
                s.thawed.insert(id);
            }
        }
        drop(s);
        self.staff();
    }

    pub fn is_paused(&self, audio: bool) -> bool {
        lock(&self.shared).paused[usize::from(audio)].is_some()
    }

    /// Stop every download of one list; the other goes on.
    pub fn cancel_list(&self, audio: bool) {
        let list = usize::from(audio);
        let ids: Vec<u64> = {
            let mut s = lock(&self.shared);
            s.paused[list] = None;
            s.status.iter().filter(|(id, st)| st.is_active() && s.list(**id) == list).map(|(id, _)| *id).collect()
        };
        for id in ids {
            self.cancel(id);
        }
    }

    pub fn cancel_all(&self) {
        self.cancel_list(false);
        self.cancel_list(true);
    }

    /// Forget a job that is over (a row was removed from the list). A job still running is left alone.
    pub fn forget(&self, id: u64) {
        let mut s = lock(&self.shared);
        if s.status.get(&id).is_some_and(JobStatus::is_active) {
            return;
        }
        s.status.remove(&id);
        s.jobs.remove(&id);
        s.cancelled.remove(&id);
        s.order.retain(|o| *o != id);
    }

    fn work(&self, list: usize) {
        loop {
            // A job waits (it stays "Queued") for a SoundCloud lookup under way to end (see `one_at_a_time`).
            while LOOKING.load(std::sync::atomic::Ordering::SeqCst) > 0 {
                std::thread::sleep(std::time::Duration::from_millis(200));
            }
            let next = {
                let mut s = lock(&self.shared);
                // The count was lowered: this place is given up, and the ones left take the queue.
                if s.workers[list] > s.parallel {
                    s.workers[list] -= 1;
                    return;
                }
                // The first job of this worker's list; none while it is paused.
                let at = if s.paused[list].is_some() { None } else { s.queue.iter().position(|id| s.list(*id) == list) };
                match at.and_then(|at| s.queue.remove(at)) {
                    Some(id) => {
                        s.status.insert(id, JobStatus::Running(Progress::default()));
                        Some(id)
                    }
                    None => {
                        s.workers[list] -= 1;
                        None
                    }
                }
            };
            let Some(id) = next else {
                // The batch is over when nothing is queued and nobody works: the next failure may ask for an update again.
                let over = {
                    let s = lock(&self.shared);
                    s.workers == [0, 0] && s.queue.is_empty()
                };
                if over {
                    lock(&self.gate).tried = false;
                }
                return;
            };
            self.execute(id);
        }
    }

    fn execute(&self, id: u64) {
        let (job, tools) = {
            let s = lock(&self.shared);
            (s.jobs.get(&id).cloned(), s.tools.clone())
        };
        let job = job.map(|j| Job { net: self.net(), ..j });
        let (Some(job), Some(tools)) = (job, tools) else {
            self.finish(id, Err(Failure::Error("yt-dlp is not installed".to_owned())));
            return;
        };
        // Taking the gate also waits for an update that another job has under way, so this one starts with the new yt-dlp.
        let epoch0 = lock(&self.gate).epoch;
        let mut result = self.run(id, &job, &tools, None);
        match &result {
            Err(Failure::Error(reason)) if needs_login(reason) => {
                // A newer yt-dlp does not sign anyone in: borrow a browser's login instead.
                if let Some(again) = self.retry_with_login(id, &job, &tools) {
                    result = again;
                }
            }
            Err(Failure::Error(_)) if self.update_helps(epoch0) => {
                // The update may have replaced the program; the same tools struct names the same path.
                result = self.run(id, &job, &tools, None);
            }
            _ => {}
        }
        self.finish(id, result);
    }

    /// A job failed because the site wants a signed-in visitor: try each browser's login in turn. `None` when it is off or none worked,
    /// so the caller keeps the real error.
    fn retry_with_login(&self, id: u64, job: &Job, tools: &Tools) -> Option<Result<Option<PathBuf>, Failure>> {
        let (_fresh, order) = self.sign_ins(&job.url);
        for signin in order {
            match self.run(id, job, tools, Some(&signin)) {
                Ok(path) => {
                    self.login_worked(&signin);
                    return Some(Ok(path));
                }
                Err(Failure::Cancelled) => return Some(Err(Failure::Cancelled)),
                Err(Failure::Error(_)) => {}
            }
        }
        None
    }

    /// A job failed under the yt-dlp of epoch `epoch0`: ask for a newer one if this batch has not yet, and say whether one arrived.
    fn update_helps(&self, epoch0: u64) -> bool {
        let mut g = lock(&self.gate);
        if !g.tried {
            g.tried = true;
            match (self.updater)() {
                Ok(true) => g.epoch += 1,
                Ok(false) => {}
                Err(e) => crate::log::error("yt-dlp update after a failure", &e),
            }
        }
        g.epoch > epoch0
    }

    /// One run of a job, started again when a pause asked for it: after a long pause (the frozen process was killed) always, and once
    /// after a failure that came right after a thaw (a connection that did not survive the freeze).
    fn run(&self, id: u64, job: &Job, tools: &Tools, signin: Option<&Signin>) -> Result<Option<PathBuf>, Failure> {
        loop {
            let result = self.attempt(id, job, tools, signin);
            let mut s = lock(&self.shared);
            let thawed = s.thawed.remove(&id);
            if matches!(result, Err(Failure::Cancelled)) {
                s.restart.remove(&id);
                return result;
            }
            if s.restart.remove(&id) || (thawed && result.is_err()) {
                continue;
            }
            return result;
        }
    }

    fn finish(&self, id: u64, result: Result<Option<PathBuf>, Failure>) {
        let mut s = lock(&self.shared);
        s.pids.remove(&id);
        let cancelled = s.cancelled.remove(&id);
        let status = match result {
            _ if cancelled => JobStatus::Cancelled,
            Ok(path) => JobStatus::Done(path),
            Err(Failure::Cancelled) => JobStatus::Cancelled,
            Err(Failure::Error(e)) => JobStatus::Failed(e),
        };
        s.status.insert(id, status);
        // The last download of a list is over: nothing of it is left to hold.
        for list in 0..2 {
            if !s.active(list) {
                s.paused[list] = None;
            }
        }
    }

    fn attempt(&self, id: u64, job: &Job, tools: &Tools, signin: Option<&Signin>) -> Result<Option<PathBuf>, Failure> {
        if lock(&self.shared).cancelled.contains(&id) {
            return Err(Failure::Cancelled);
        }
        let args = build_args(job, tools, signin);
        let mut child = crate::ffmpeg::command(&tools.ytdlp)
            .args(&args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| Failure::Error(format!("yt-dlp could not start: {e}")))?;
        {
            let mut s = lock(&self.shared);
            s.pids.insert(id, child.id());
            // Started while its list is paused (a worker was between the check and the start): it is born frozen.
            if s.paused[s.list(id)].is_some() {
                crate::freeze::freeze(child.id());
            }
            // Cancelled between the check and the start: the process is already ours to stop.
            if s.cancelled.contains(&id) {
                drop(s);
                let _ = child.kill();
                let _ = child.wait();
                return Err(Failure::Cancelled);
            }
        }
        // What yt-dlp says about its own failures goes to its error output; read on the side so a full pipe never stops it.
        let stderr = child.stderr.take().map(|e| {
            std::thread::spawn(move || {
                let mut lines = Vec::new();
                for line in lossy_lines(e) {
                    lines.push(line);
                    if lines.len() > 60 {
                        lines.remove(0);
                    }
                }
                lines
            })
        });
        let mut path = None;
        if let Some(out) = child.stdout.take() {
            for line in lossy_lines(out) {
                if let Some(p) = parse_progress(&line) {
                    let mut s = lock(&self.shared);
                    if s.status.get(&id).is_some_and(JobStatus::is_active) {
                        s.status.insert(id, JobStatus::Running(p));
                    }
                } else if let Some(file) = line.strip_prefix("FILE:") {
                    path = Some(PathBuf::from(file.trim()));
                }
            }
        }
        let status = child.wait().map_err(|e| Failure::Error(e.to_string()))?;
        let said = stderr.and_then(|h| h.join().ok()).unwrap_or_default();
        remove_empty(&work_dir(&job.folder));
        if lock(&self.shared).cancelled.contains(&id) {
            return Err(Failure::Cancelled);
        }
        if status.success() {
            // The comment was left alone by yt-dlp: a Suno id in it goes to YAIOL_AIID, and the page address goes into
            // the comment when asked for. A failure here never fails the download: the file is there, as yt-dlp left it, and the log
            // says what happened.
            if let Some(file) = &path {
                let marks = crate::aiid::Marks { comment: job.link.then_some(job.url.as_str()), url_tag: job.url_tag.map(|t| (t, job.url.as_str())), move_id: job.aiid };
                // What ffmpeg is asked to write where the tag library cannot.
                let written: Vec<(&str, &str)> = marks.comment.map(|c| ("comment", c)).into_iter().chain(marks.url_tag.map(|(t, u)| (t.name(), u))).collect();
                let done = if crate::aiid::handles(file) {
                    if job.aiid || !written.is_empty() {
                        crate::aiid::finish(file, marks).map(|_| ())
                    } else {
                        Ok(())
                    }
                } else {
                    match crate::ffmpeg::locate(tools.ffmpeg_dir.as_deref()) {
                        _ if written.is_empty() => Ok(()),
                        Some(ffmpeg) => crate::aiid::remux(&ffmpeg, file, &written, &work_dir(&job.folder)),
                        None => Err("ffmpeg is not installed: the tags were not written".to_owned()),
                    }
                };
                if let Err(e) = done {
                    crate::log::error("tags", &format!("{}: {e}", file.display()));
                }
                remove_empty(&work_dir(&job.folder));
            }
            return Ok(path);
        }
        let reason = said.iter().rev().find(|l| l.contains("ERROR")).or(said.last()).map(|l| l.trim().trim_start_matches("ERROR:").trim().to_owned());
        let reason = reason.filter(|r| !r.is_empty()).unwrap_or_else(|| format!("yt-dlp stopped ({status})"));
        crate::log::error("download", &format!("{}\n{}\n{}", crate::log::command_line(&tools.ytdlp, &args), said.join("\n"), status));
        Err(Failure::Error(reason))
    }
}

/// Stop a process and what it started (yt-dlp starts ffmpeg to merge).
fn kill_tree(pid: u32) {
    #[cfg(windows)]
    let _ = crate::ffmpeg::command(std::path::Path::new("taskkill")).args(["/PID", &pid.to_string(), "/T", "/F"]).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).status();
    #[cfg(not(windows))]
    {
        // The children first, then the process itself.
        let _ = std::process::Command::new("pkill").args(["-TERM", "-P", &pid.to_string()]).status();
        let _ = std::process::Command::new("kill").args(["-TERM", &pid.to_string()]).status();
        // A frozen process only acts on the signal once it runs again.
        let _ = std::process::Command::new("pkill").args(["-CONT", "-P", &pid.to_string()]).status();
        let _ = std::process::Command::new("kill").args(["-CONT", &pid.to_string()]).status();
    }
}

/// The sub-folder of a destination on another disk than the system's that holds the working files while they are written.
const WORK_FOLDER: &str = "_downloading";

/// Where yt-dlp writes the working files of a download into `folder`. On the system's disk: the system's temporary folder, one
/// sub-folder per destination (so two destinations never share a half-written file, and a retry finds its own). On another disk: a
/// folder inside the destination, so that finishing is a move and not a copy of the whole file. The same for every run of a job,
/// which is what lets a download carry on from its `.part` file.
pub fn work_dir(folder: &Path) -> PathBuf {
    let system = std::env::temp_dir();
    if !same_disk(folder, &system) {
        return folder.join(WORK_FOLDER);
    }
    let mut hasher = std::hash::DefaultHasher::new();
    std::hash::Hash::hash(folder, &mut hasher);
    system.join("yaiol-media-downloader").join(format!("{:016x}", std::hash::Hasher::finish(&hasher)))
}

/// Both paths are on one disk: the same drive letter or share.
#[cfg(windows)]
fn same_disk(a: &Path, b: &Path) -> bool {
    let drive = |p: &Path| match p.components().next() {
        Some(std::path::Component::Prefix(prefix)) => Some(prefix.as_os_str().to_ascii_lowercase()),
        _ => None,
    };
    drive(a).is_some() && drive(a) == drive(b)
}

/// Both paths are on one disk: the same device, asked of the nearest folder of each that exists.
#[cfg(not(windows))]
fn same_disk(a: &Path, b: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    let device = |p: &Path| p.ancestors().find_map(|p| std::fs::metadata(p).ok()).map(|m| m.dev());
    device(a).is_some() && device(a) == device(b)
}

/// Removes the working folder of a finished run, and the folders inside it, as far as they are empty: what a stopped or failed
/// download left stays, for the retry.
fn remove_empty(dir: &Path) {
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        if entry.file_type().is_ok_and(|t| t.is_dir()) {
            remove_empty(&entry.path());
        }
    }
    let _ = std::fs::remove_dir(dir);
}

/// Every argument of one yt-dlp run. The program's own config files are ignored, so a machine's setup cannot change what a job does.
pub fn build_args(job: &Job, tools: &Tools, signin: Option<&Signin>) -> Vec<OsString> {
    // The cache is yt-dlp's own folder beside it: the default one (the user's home) may be unwritable.
    let mut a: Vec<OsString> = vec![OsString::from("--ignore-config"), OsString::from("--cache-dir"), crate::ytdlp::cache_dir(&tools.ytdlp).into_os_string()];
    let mut push = |s: &str| a.push(OsString::from(s));
    // A playlist was already opened into its videos by the probe: a link here is one video.
    push("--no-playlist");
    push("--no-warnings");
    push("--newline");
    // yt-dlp writes in the Windows code page otherwise: a curly apostrophe is one byte that is not UTF-8, and a character the page lacks is lost.
    push("--encoding");
    push("utf-8");
    push("--progress");
    push("--progress-template");
    push("download:MDPROG %(progress.downloaded_bytes)s %(progress.total_bytes)s %(progress.total_bytes_estimate)s %(progress.speed)s %(progress.eta)s %(info.vcodec)s %(info.acodec)s");
    // Where the finished file ended up. --print stops yt-dlp from downloading unless told otherwise.
    push("--print");
    push("after_move:FILE:%(filepath)s");
    push("--no-simulate");
    #[cfg(windows)]
    push("--windows-filenames");
    push("-o");
    push(&job.name);
    push(match job.overwrite {
        Overwrite::Skip => "--no-overwrites",
        Overwrite::Replace => "--force-overwrites",
    });
    for arg in job.preset.args() {
        a.push(OsString::from(arg));
    }
    if let (Some(tags), true) = (&job.tags, job.preset.is_audio()) {
        a.extend(tags.args(matches!(job.preset.mode, crate::preset::Mode::Audio { format: crate::preset::AudioFormat::Opus | crate::preset::AudioFormat::Best })).into_iter().map(OsString::from));
    }
    match &job.net {
        Net::Free => {}
        Net::Relay(address) => a.extend([OsString::from("--proxy"), OsString::from(address)]),
        Net::Limit(rate) => a.extend([OsString::from("--limit-rate"), OsString::from(rate.to_string())]),
    }
    a.push(OsString::from("-P"));
    a.push(job.folder.clone().into_os_string());
    // The working files (.part, .ytdl, the pieces) are not written among the user's files: only the finished file is moved there.
    let mut temp = OsString::from("temp:");
    temp.push(work_dir(&job.folder));
    a.extend([OsString::from("-P"), temp]);
    if let Some(dir) = &tools.ffmpeg_dir {
        a.push(OsString::from("--ffmpeg-location"));
        a.push(dir.clone().into_os_string());
    }
    a.extend(crate::deno::runtime_args(tools.deno.as_deref()));
    if let Some(s) = signin {
        a.extend(s.args());
    }
    a.push(OsString::from("--"));
    a.push(OsString::from(&job.url));
    a
}

/// The lines of a process's output. A line that is not valid UTF-8 is read with its bad bytes replaced, never the end of the output: the
/// std line reader gives up at the first one, and with it every line after (the file's path, the reason of a failure).
fn lossy_lines<R: std::io::Read>(from: R) -> impl Iterator<Item = String> {
    BufReader::new(from).split(b'\n').map_while(Result::ok).map(|b| String::from_utf8_lossy(&b).trim_end_matches('\r').to_owned())
}

/// One line of the progress template: `MDPROG <downloaded> <total> <estimated total> <speed> <eta> <video codec> <audio codec>`, `NA` for what is not known and
/// `none` for a codec the file does not hold.
pub fn parse_progress(line: &str) -> Option<Progress> {
    let rest = line.strip_prefix("MDPROG ")?;
    let f: Vec<&str> = rest.split_whitespace().collect();
    let num = |i: usize| f.get(i).and_then(|v| v.parse::<f64>().ok()).filter(|n| n.is_finite() && *n >= 0.0);
    let total = num(1).filter(|t| *t > 0.0).or_else(|| num(2).filter(|t| *t > 0.0));
    let fraction = match (num(0), total) {
        (Some(done), Some(total)) => Some((done / total).clamp(0.0, 1.0) as f32),
        _ => None,
    };
    // Only a plain "none" says a file holds one half: an unknown codec says nothing.
    let part = match (f.get(5).copied(), f.get(6).copied()) {
        (Some("none"), Some(audio)) if audio != "none" => Some(Part::Audio),
        (Some(video), Some("none")) if video != "none" => Some(Part::Video),
        _ => None,
    };
    Some(Progress { part, fraction, speed: num(3).map(|v| v as u64), eta: num(4).map(|v| v as u64) })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::preset::seeded;
    use std::{fs, path::Path, sync::atomic::{AtomicUsize, Ordering}, time::{Duration, Instant}};

    #[test]
    fn the_working_files_go_to_the_system_temporary_folder_only_from_its_own_disk() {
        let near = std::env::temp_dir().join("a destination");
        let dir = work_dir(&near);
        assert!(dir.starts_with(std::env::temp_dir().join("yaiol-media-downloader")), "{dir:?}");
        assert_eq!(dir, work_dir(&near), "a retry finds its own files");
        assert_ne!(dir, work_dir(&std::env::temp_dir().join("another")));
        #[cfg(windows)]
        assert_eq!(work_dir(Path::new(r"\\server\share\music")), Path::new(r"\\server\share\music").join(WORK_FOLDER));
        let root = std::env::temp_dir().join(format!("mdld-empty-{}", std::process::id()));
        std::fs::create_dir_all(root.join("sub/deeper")).unwrap();
        std::fs::write(root.join("sub/kept.part"), "x").unwrap();
        remove_empty(&root);
        assert!(root.join("sub/kept.part").is_file() && !root.join("sub/deeper").exists(), "only what is empty goes");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_line_that_is_not_utf8_does_not_end_the_output() {
        let bytes: &[u8] = b"MDPROG 1 2\r\nFILE:It\x92s\nFILE:after\n";
        let lines: Vec<String> = lossy_lines(bytes).collect();
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[2], "FILE:after");
        assert!(lines[1].starts_with("FILE:It"));
    }

    #[test]
    fn yt_dlp_is_asked_for_utf8() {
        let args = build_args(&job(), &Tools { ytdlp: PathBuf::from("y"), ffmpeg_dir: None, deno: None }, None);
        let at = args.iter().position(|a| a == "--encoding").expect("--encoding");
        assert_eq!(args[at + 1], "utf-8");
    }

    #[test]
    fn a_progress_line_is_read_and_what_is_unknown_stays_unknown() {
        let p = parse_progress("MDPROG 500 1000 NA 2048.5 12").unwrap();
        assert_eq!((p.fraction, p.speed, p.eta), (Some(0.5), Some(2048), Some(12)));
        let p = parse_progress("MDPROG 300 NA 600 NA NA").unwrap();
        assert_eq!((p.fraction, p.speed, p.eta), (Some(0.5), None, None), "the estimate stands in for the total");
        let p = parse_progress("MDPROG NA NA NA NA NA").unwrap();
        assert_eq!(p, Progress::default());
        let part = |codecs: &str| parse_progress(&format!("MDPROG 1 2 NA NA NA {codecs}")).unwrap().part;
        assert_eq!((part("vp09.00.40.08 none"), part("none opus")), (Some(Part::Video), Some(Part::Audio)), "the two halves of a video");
        assert_eq!((part("avc1 mp4a"), part("NA NA"), part("none none")), (None, None, None), "one file with both, or nothing said");
        assert_eq!(parse_progress("[download] 50%").unwrap_or_default(), Progress::default());
        assert!(parse_progress("[download] 50%").is_none());
        assert_eq!(parse_progress("MDPROG 900 600 NA 1 1").unwrap().fraction, Some(1.0), "never above the whole");
    }

    #[test]
    fn the_command_ignores_the_machines_config_and_ends_with_the_link() {
        let job = Job { url: "https://example.test/v".into(), preset: seeded(false).remove(0), folder: PathBuf::from("out dir"), name: crate::destination::template(crate::destination::DEFAULT_PATTERN), overwrite: Overwrite::Skip, tags: None, link: false, aiid: false, url_tag: None, net: Net::Free };
        let tools = Tools { ytdlp: PathBuf::from("yt-dlp"), ffmpeg_dir: Some(PathBuf::from("ff")), deno: None };
        let a: Vec<String> = build_args(&job, &tools, None).iter().map(|s| s.to_string_lossy().into_owned()).collect();
        assert_eq!(a[0], "--ignore-config");
        assert_eq!(&a[a.len() - 2..], ["--", "https://example.test/v"], "a link is never read as an option");
        assert!(a.windows(2).any(|w| w == ["-P", "out dir"]));
        assert!(a.windows(2).any(|w| w[0] == "-P" && w[1].starts_with("temp:")), "the working files go elsewhere");
        assert!(a.windows(2).any(|w| w == ["--ffmpeg-location", "ff"]));
        assert!(a.contains(&"--no-overwrites".to_owned()));
        let over = Job { overwrite: Overwrite::Replace, ..job };
        let a: Vec<String> = build_args(&over, &tools, None).iter().map(|s| s.to_string_lossy().into_owned()).collect();
        assert!(a.contains(&"--force-overwrites".to_owned()));
    }

    #[test]
    fn yt_dlp_is_given_the_installed_deno_and_nothing_when_there_is_none() {
        let job = Job { url: "https://example.test/v".into(), preset: seeded(false).remove(0), folder: PathBuf::from("out"), name: crate::destination::template(crate::destination::DEFAULT_PATTERN), overwrite: Overwrite::Skip, tags: None, link: false, aiid: false, url_tag: None, net: Net::Free };
        let without = Tools { ytdlp: PathBuf::from("yt-dlp"), ffmpeg_dir: None, deno: None };
        let a: Vec<String> = build_args(&job, &without, None).iter().map(|s| s.to_string_lossy().into_owned()).collect();
        assert!(!a.contains(&"--js-runtimes".to_owned()));
        let with = Tools { deno: Some(PathBuf::from("dn/deno")), ..without };
        let a: Vec<String> = build_args(&job, &with, None).iter().map(|s| s.to_string_lossy().into_owned()).collect();
        assert!(a.windows(2).any(|w| w == ["--js-runtimes", "deno:dn/deno"]));
    }

    // A stand-in for yt-dlp: it fails until a file named `ok` sits beside it, then it reports progress and a finished file.
    fn fake(dir: &Path) -> PathBuf {
        fs::create_dir_all(dir).unwrap();
        #[cfg(windows)]
        let (name, body) = ("fake-ytdlp.cmd", "@echo off\r\nif exist \"%~dp0ok\" goto ok\r\necho ERROR: this site changed 1>&2\r\nexit /b 1\r\n:ok\r\necho MDPROG 50 100 NA 10 3\r\necho FILE:%~dp0video.mp4\r\nexit /b 0\r\n");
        #[cfg(not(windows))]
        let (name, body) = ("fake-ytdlp.sh", "#!/bin/sh\nd=$(dirname \"$0\")\nif [ -e \"$d/ok\" ]; then echo 'MDPROG 50 100 NA 10 3'; echo \"FILE:$d/video.mp4\"; exit 0; fi\necho 'ERROR: this site changed' >&2\nexit 1\n");
        let path = dir.join(name);
        fs::write(&path, body).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        }
        path
    }

    fn scratch(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("yaiol-mdld-run-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn the_speed_is_what_arrived_over_the_last_second() {
        let (mut meter, start) = (Meter::default(), Instant::now());
        let at = |ms| start + Duration::from_millis(ms);
        assert_eq!(meter.read(5_000, at(0)), 0, "what came before the first look does not count");
        assert_eq!(meter.read(6_000, at(400)), 0, "not yet a second");
        assert_eq!(meter.read(7_000, at(1000)), 2_000);
        assert_eq!(meter.read(9_000, at(1500)), 2_000, "the figure holds until the next second");
        assert_eq!(meter.read(7_000, at(2000)), 0, "nothing arrived");
    }

    #[test]
    fn yt_dlp_is_sent_through_the_relay_or_given_its_part_of_the_limit() {
        let tools = Tools { ytdlp: PathBuf::from("y"), ffmpeg_dir: None, deno: None };
        let words = |net: Net| -> Vec<String> { build_args(&Job { net, ..job() }, &tools, None).iter().map(|s| s.to_string_lossy().into_owned()).collect() };
        let relayed = words(Net::Relay("http://127.0.0.1:5".to_owned()));
        assert!(relayed.windows(2).any(|w| w == ["--proxy", "http://127.0.0.1:5"]) && !relayed.iter().any(|w| w == "--limit-rate"));
        assert!(words(Net::Limit(256_000)).windows(2).any(|w| w == ["--limit-rate", "256000"]));
        assert!(!words(Net::Free).iter().any(|w| w == "--proxy" || w == "--limit-rate"));
    }

    // A stand-in that takes about a second.
    fn slow(dir: &Path) -> PathBuf {
        fs::create_dir_all(dir).unwrap();
        #[cfg(windows)]
        let (name, body) = ("slow.cmd", "@echo off\r\nping -n 3 127.0.0.1 >nul\r\nexit /b 0\r\n");
        #[cfg(not(windows))]
        let (name, body) = ("slow.sh", "#!/bin/sh\nsleep 2\n");
        let path = dir.join(name);
        fs::write(&path, body).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        }
        path
    }

    #[test]
    fn the_count_at_once_changes_while_downloads_run() {
        let dir = scratch("parallel");
        let ytdlp = slow(&dir);
        let r = Runner::new(Arc::new(|| Ok(false)));
        r.set_tools(Some(Tools { ytdlp, ffmpeg_dir: None, deno: None }));
        r.set_parallel(1);
        for _ in 0..5 {
            r.submit(job());
        }
        let running = || r.snapshot().iter().filter(|(_, s)| matches!(s, JobStatus::Running(_))).count();
        let done = || r.snapshot().iter().filter(|(_, s)| matches!(s, JobStatus::Done(_))).count();
        // Waited for, not slept for: another test's lookup may hold the downloads back for a moment.
        let until = |what: &dyn Fn() -> bool| {
            let end = Instant::now() + Duration::from_secs(20);
            while !what() {
                assert!(Instant::now() < end, "{:?}", r.snapshot());
                std::thread::sleep(Duration::from_millis(20));
            }
        };
        until(&|| running() == 1);
        r.set_parallel(3);
        until(&|| running() == 3);
        r.set_parallel(1);
        // The three under way end; then one alone takes the rest.
        until(&|| done() >= 3 && running() == 1);
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(running(), 1, "lowered, no other starts until the count fits");
        let snap = wait_over(&r, 5);
        assert!(snap.iter().all(|(_, s)| matches!(s, JobStatus::Done(_))), "{snap:?}");
        let _ = fs::remove_dir_all(dir);
    }

    fn job() -> Job {
        Job { url: "https://example.test/v".into(), preset: seeded(false).remove(0), folder: PathBuf::from("."), name: crate::destination::template(crate::destination::DEFAULT_PATTERN), overwrite: Overwrite::Skip, tags: None, link: false, aiid: false, url_tag: None, net: Net::Free }
    }

    fn wait_over(r: &Runner, n: usize) -> Vec<(u64, JobStatus)> {
        let end = Instant::now() + Duration::from_secs(30);
        loop {
            let snap = r.snapshot();
            if snap.len() == n && snap.iter().all(|(_, s)| !s.is_active()) {
                return snap;
            }
            assert!(Instant::now() < end, "the jobs did not end: {snap:?}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn a_download_waits_for_a_lookup_that_is_under_way() {
        let dir = scratch("looking");
        let ytdlp = fake(&dir);
        fs::write(dir.join("ok"), "").unwrap();
        let r = Runner::new(Arc::new(|| Ok(false)));
        r.set_tools(Some(Tools { ytdlp, ffmpeg_dir: None, deno: None }));
        let lookup = Looking::begin();
        let id = r.submit(job());
        std::thread::sleep(Duration::from_millis(700));
        assert!(matches!(r.status(id), Some(JobStatus::Queued)), "{:?}", r.status(id));
        drop(lookup);
        let snap = wait_over(&r, 1);
        assert!(matches!(&snap[0].1, JobStatus::Done(Some(_))), "{:?}", snap[0].1);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn only_soundcloud_is_kept_away_from_its_own_downloads() {
        assert!(one_at_a_time("https://soundcloud.com/a/sets/b") && one_at_a_time("https://on.SoundCloud.com/x"));
        assert!(!one_at_a_time("https://www.youtube.com/watch?v=x"));
    }

    #[test]
    fn a_job_that_works_is_done_with_the_file_yt_dlp_named() {
        let dir = scratch("ok");
        let ytdlp = fake(&dir);
        fs::write(dir.join("ok"), b"").unwrap();
        let r = Runner::new(Arc::new(|| panic!("nothing failed, nothing to update")));
        r.set_tools(Some(Tools { ytdlp, ffmpeg_dir: None, deno: None }));
        r.submit(job());
        let snap = wait_over(&r, 1);
        assert!(matches!(&snap[0].1, JobStatus::Done(Some(p)) if p.ends_with("video.mp4")), "{:?}", snap[0].1);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_failure_asks_for_a_newer_yt_dlp_once_and_tries_again_once() {
        let dir = scratch("retry");
        let ytdlp = fake(&dir);
        let calls = Arc::new(AtomicUsize::new(0));
        let (c, d) = (Arc::clone(&calls), dir.clone());
        // The "update" is what makes the stand-in work.
        let r = Runner::new(Arc::new(move || {
            c.fetch_add(1, Ordering::SeqCst);
            fs::write(d.join("ok"), b"").unwrap();
            Ok(true)
        }));
        r.set_tools(Some(Tools { ytdlp, ffmpeg_dir: None, deno: None }));
        r.set_parallel(3);
        for _ in 0..3 {
            r.submit(job());
        }
        let snap = wait_over(&r, 3);
        assert!(snap.iter().all(|(_, s)| matches!(s, JobStatus::Done(_))), "{snap:?}");
        assert_eq!(calls.load(Ordering::SeqCst), 1, "three failures of one batch ask once");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn with_nothing_newer_the_real_error_is_shown_and_nothing_loops() {
        let dir = scratch("none");
        let ytdlp = fake(&dir);
        let calls = Arc::new(AtomicUsize::new(0));
        let c = Arc::clone(&calls);
        let r = Runner::new(Arc::new(move || {
            c.fetch_add(1, Ordering::SeqCst);
            Ok(false)
        }));
        r.set_tools(Some(Tools { ytdlp, ffmpeg_dir: None, deno: None }));
        r.set_parallel(1);
        r.submit(job());
        r.submit(job());
        let snap = wait_over(&r, 2);
        for (_, s) in &snap {
            assert!(matches!(s, JobStatus::Failed(e) if e.contains("this site changed")), "{s:?}");
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        // A new batch may ask again.
        r.submit(job());
        wait_over(&r, 3);
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        let _ = fs::remove_dir_all(dir);
    }

    // A stand-in for a yt-dlp that asks for a sign-in unless it is given the login of `accept`: every call is written to `calls.txt`.
    fn fake_sign_in(dir: &Path, accept: &str) -> PathBuf {
        fs::create_dir_all(dir).unwrap();
        let json = r#"{"id":"a","title":"A film","webpage_url":"https://example.test/a"}"#;
        #[cfg(windows)]
        let (name, body) = (
            "fake-signin.cmd",
            format!(
                "@echo off\r\necho %*>>\"%~dp0calls.txt\"\r\necho %* | findstr /c:\"{accept}\" >nul\r\nif %errorlevel%==0 goto ok\r\necho ERROR: [youtube] x: Sign in to confirm your age. Use --cookies-from-browser or --cookies 1>&2\r\nexit /b 1\r\n:ok\r\necho %* | findstr /c:\" -J \" >nul\r\nif %errorlevel%==0 (\r\necho {json}\r\nexit /b 0\r\n)\r\necho FILE:%~dp0video.mp4\r\nexit /b 0\r\n"
            ),
        );
        #[cfg(not(windows))]
        let (name, body) = (
            "fake-signin.sh",
            format!(
                "#!/bin/sh\nd=$(dirname \"$0\")\necho \"$*\" >> \"$d/calls.txt\"\ncase \"$*\" in *\"{accept}\"*)\ncase \"$*\" in *\" -J \"*) echo '{json}'; exit 0;; esac\necho \"FILE:$d/video.mp4\"; exit 0;; esac\necho 'ERROR: [youtube] x: Sign in to confirm your age. Use --cookies-from-browser or --cookies' >&2\nexit 1\n"
            ),
        );
        let path = dir.join(name);
        fs::write(&path, body).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        }
        path
    }

    fn calls(dir: &Path) -> Vec<String> {
        fs::read_to_string(dir.join("calls.txt")).unwrap_or_default().lines().map(|l| l.trim().to_owned()).collect()
    }

    fn browsers(list: &[&str]) -> Option<Vec<String>> {
        Some(list.iter().map(|b| (*b).to_owned()).collect())
    }

    #[test]
    fn a_video_that_wants_a_sign_in_borrows_the_login_of_the_browser_that_has_one_and_remembers_it() {
        let dir = scratch("login");
        let ytdlp = fake_sign_in(&dir, "--cookies-from-browser edge");
        // Nothing to update: the updater must not even be asked about a sign-in.
        let r = Runner::new(Arc::new(|| panic!("a sign-in is not a reason to update")));
        r.set_tools(Some(Tools { ytdlp, ffmpeg_dir: None, deno: None }));
        r.set_parallel(1);
        r.set_login(browsers(&["chrome", "edge"]));
        r.submit(job());
        r.submit(job());
        let snap = wait_over(&r, 2);
        assert!(snap.iter().all(|(_, s)| matches!(s, JobStatus::Done(Some(_)))), "{snap:?}");
        let c = calls(&dir);
        assert_eq!(c.len(), 5, "{c:?}");
        assert!(!c[0].contains("--cookies-from-browser"), "the first try has no browser");
        assert!(c[1].contains("--cookies-from-browser chrome") && c[2].contains("--cookies-from-browser edge"));
        assert!(!c[3].contains("--cookies-from-browser"), "the second video also starts plain");
        assert!(c[4].contains("--cookies-from-browser edge"), "then goes straight to the browser that worked: {c:?}");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn fresh_cookies_from_the_browser_extension_are_tried_first_and_their_file_is_gone_afterwards() {
        use std::io::{Read, Write};
        let dir = scratch("login-extension");
        let ytdlp = fake_sign_in(&dir, "cookies-link.txt");
        let r = Runner::new(Arc::new(|| panic!("a sign-in is not a reason to update")));
        r.set_tools(Some(Tools { ytdlp, ffmpeg_dir: None, deno: None }));
        r.set_parallel(1);
        // A browser is on the list, to show the extension comes before it.
        r.set_login(browsers(&["edge"]));
        let file = dir.join("cookies-link.txt");
        let link = crate::cookie_link::Link::new(file.clone());
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        link.listen(listener);
        r.set_cookie_link(link.clone());
        let ask = move |method: &str, path: &str, body: &str| {
            let mut conn = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
            write!(conn, "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n{}: 1\r\nContent-Length: {}\r\n\r\n{body}", crate::cookie_link::HEADER, body.len()).unwrap();
            let mut said = String::new();
            conn.read_to_string(&mut said).unwrap();
            said
        };
        let extension = std::thread::spawn(move || {
            assert!(ask("GET", "/wait", "").contains("200 OK"));
            ask("POST", "/cookies", ".example.test\tTRUE\t/\tTRUE\t0\tSID\tabc\n");
        });
        let started = std::time::Instant::now();
        while !link.present() && started.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(20));
        }
        r.submit(job());
        let snap = wait_over(&r, 1);
        extension.join().unwrap();
        assert!(matches!(&snap[0].1, JobStatus::Done(Some(_))), "{snap:?}");
        let c = calls(&dir);
        assert_eq!(c.len(), 2, "{c:?}");
        assert!(!c[0].contains("--cookies"), "the first try is plain");
        assert!(c[1].contains("--cookies") && c[1].contains("cookies-link.txt") && !c[1].contains("--cookies-from-browser"), "{c:?}");
        assert!(!file.exists(), "the cookies are removed once the retry is over");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn with_the_login_switched_off_no_browser_is_touched_and_the_real_error_is_shown() {
        let dir = scratch("login-off");
        let ytdlp = fake_sign_in(&dir, "--cookies-from-browser edge");
        let r = Runner::new(Arc::new(|| panic!("a sign-in is not a reason to update")));
        r.set_tools(Some(Tools { ytdlp, ffmpeg_dir: None, deno: None }));
        r.set_login(None);
        r.submit(job());
        let snap = wait_over(&r, 1);
        assert!(matches!(&snap[0].1, JobStatus::Failed(e) if e.contains("Sign in to confirm")), "{:?}", snap[0].1);
        assert_eq!(calls(&dir).len(), 1);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn when_no_browser_has_a_login_the_real_error_is_shown_after_one_try_each() {
        let dir = scratch("login-none");
        let ytdlp = fake_sign_in(&dir, "--cookies-from-browser vivaldi");
        let r = Runner::new(Arc::new(|| panic!("a sign-in is not a reason to update")));
        r.set_tools(Some(Tools { ytdlp, ffmpeg_dir: None, deno: None }));
        r.set_login(browsers(&["chrome", "edge"]));
        r.submit(job());
        let snap = wait_over(&r, 1);
        assert!(matches!(&snap[0].1, JobStatus::Failed(e) if e.contains("Sign in to confirm")), "{:?}", snap[0].1);
        assert_eq!(calls(&dir).len(), 3, "the plain try, then chrome and edge once each");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_link_that_wants_a_sign_in_is_looked_up_with_a_browsers_login_too() {
        let dir = scratch("login-lookup");
        let ytdlp = fake_sign_in(&dir, "--cookies-from-browser edge");
        let r = Runner::new(Arc::new(|| Ok(false)));
        r.set_login(browsers(&["chrome", "edge"]));
        let items = r.lookup(&ytdlp, "https://example.test/a", &Default::default()).unwrap();
        assert_eq!((items.len(), items[0].title.as_str()), (1, "A film"));
        let off = Runner::new(Arc::new(|| Ok(false)));
        assert!(off.lookup(&ytdlp, "https://example.test/a", &Default::default()).unwrap_err().contains("Sign in to confirm"));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn an_audio_file_is_tagged_by_yt_dlp_without_overwriting_the_comment() {
        let tags = Tags { album: Some(r"A: 100% b".to_owned()), track: Some((3, 12)) };
        let tools = Tools { ytdlp: PathBuf::from("yt-dlp"), ffmpeg_dir: None, deno: None };
        let words = |p: Preset, t: Option<Tags>| -> Vec<String> { build_args(&Job { preset: p, tags: t, ..job() }, &tools, None).iter().map(|s| s.to_string_lossy().into_owned()).collect() };
        let mp3 = || seeded(true).into_iter().find(|p| p.id == "audio-mp3").unwrap();
        let audio = words(mp3(), Some(tags));
        for want in ["--embed-metadata", "--embed-thumbnail", "post_process::(?P<webpage_url>)", r"A\: 100%% b:%(album)s", "3/12:%(meta_track)s"] {
            assert!(audio.contains(&want.to_owned()), "{want}: {audio:?}");
        }
        assert!(!audio.iter().any(|x| x.contains("meta_purl")), "the address tag is the app's own setting");
        assert!(!audio.iter().any(|x| x.contains("description")), "the site's description is yt-dlp's own business");
        let opus = seeded(true).into_iter().find(|p| p.id == "audio-opus").unwrap();
        assert!(words(opus, Some(Tags::default())).contains(&"post_process::(?P<description>)".to_owned()), "an opus keeps its comment in DESCRIPTION");
        let best = seeded(true).into_iter().find(|p| p.id == "audio-best").unwrap();
        assert!(words(best, Some(Tags::default())).contains(&"post_process::(?P<description>)".to_owned()), "the site's own format may be an opus");
        assert!(!audio.iter().any(|x| x.contains("movflags")), "the option that made the files unreadable is gone");
        assert!(!words(seeded(false).remove(0), Some(Tags::default())).iter().any(|x| x.contains("metadata")), "a video is left alone");
        assert!(!words(mp3(), None).iter().any(|x| x.contains("metadata")), "tagging off leaves the file as the site made it");
    }

    #[test]
    fn the_sign_in_is_named_just_before_the_link_and_only_when_asked() {
        let tools = Tools { ytdlp: PathBuf::from("yt-dlp"), ffmpeg_dir: None, deno: None };
        let words = |s: Option<&Signin>| -> Vec<String> { build_args(&job(), &tools, s).iter().map(|s| s.to_string_lossy().into_owned()).collect() };
        let a = words(Some(&Signin::Browser("firefox".to_owned())));
        assert_eq!(&a[a.len() - 4..], ["--cookies-from-browser", "firefox", "--", "https://example.test/v"]);
        let a = words(Some(&Signin::File(PathBuf::from("c.txt"))));
        assert_eq!(&a[a.len() - 4..], ["--cookies", "c.txt", "--", "https://example.test/v"]);
        assert!(!words(None).iter().any(|x| x.contains("cookies")));
    }

    #[test]
    fn a_cookies_file_is_tried_before_any_browser_even_with_the_browsers_off() {
        let dir = scratch("login-file");
        let file = dir.join("cookies.txt");
        let ytdlp = fake_sign_in(&dir, "--cookies ");
        fs::write(&file, "# Netscape HTTP Cookie File\n").unwrap();
        let r = Runner::new(Arc::new(|| panic!("a sign-in is not a reason to update")));
        r.set_tools(Some(Tools { ytdlp: ytdlp.clone(), ffmpeg_dir: None, deno: None }));
        r.set_login(None);
        r.set_cookies_file(Some(file.clone()));
        r.submit(job());
        let snap = wait_over(&r, 1);
        assert!(matches!(&snap[0].1, JobStatus::Done(Some(_))), "{:?}", snap[0].1);
        let c = calls(&dir);
        assert_eq!(c.len(), 2, "{c:?}");
        assert!(c[1].contains("--cookies ") && !c[1].contains("--cookies-from-browser"));
        // A file that is gone is not tried.
        fs::remove_file(&file).unwrap();
        r.submit(job());
        wait_over(&r, 2);
        assert_eq!(calls(&dir).len(), 3, "only the plain try: {:?}", calls(&dir));
        let _ = fs::remove_dir_all(dir);
    }

    /// Needs the network, the installed programs and their folders in the environment (`MDLD_YTDLP`, `MDLD_FFMPEG_DIR`): downloads a
    /// 19 second clip through the real yt-dlp as video and as sound, and checks the files. Run with `--ignored`.
    #[test]
    #[ignore]
    fn a_real_clip_is_downloaded_as_video_and_as_sound() {
        let ytdlp = PathBuf::from(std::env::var("MDLD_YTDLP").expect("MDLD_YTDLP"));
        let ffmpeg_dir = PathBuf::from(std::env::var("MDLD_FFMPEG_DIR").expect("MDLD_FFMPEG_DIR"));
        let out = scratch("real");
        let r = Runner::new(Arc::new(|| Ok(false)));
        r.set_tools(Some(Tools { ytdlp, ffmpeg_dir: Some(ffmpeg_dir), deno: None }));
        let presets: Vec<_> = seeded(false).into_iter().chain(seeded(true)).collect();
        for id in ["video-mp4-720", "audio-mp3"] {
            let preset = presets.iter().find(|p| p.id == id).unwrap().clone();
            r.submit(Job { url: "https://www.youtube.com/watch?v=jNQXAC9IVRw".into(), preset, folder: out.clone(), name: crate::destination::template(crate::destination::DEFAULT_PATTERN), overwrite: Overwrite::Skip, tags: None, link: false, aiid: false, url_tag: None, net: Net::Free });
        }
        let snap = wait_over(&r, 2);
        for (_, s) in &snap {
            assert!(matches!(s, JobStatus::Done(Some(p)) if p.is_file()), "{s:?}");
        }
        let names: Vec<String> = fs::read_dir(&out).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        eprintln!("{names:?}");
        assert!(names.iter().any(|n| n.ends_with(".mp4")) && names.iter().any(|n| n.ends_with(".mp3")), "{names:?}");
        let _ = fs::remove_dir_all(out);
    }

    /// Needs what the other real download needs, and `MDLD_DENO`: a sound download starts under a very low limit, which is then lifted.
    #[test]
    #[ignore]
    fn a_real_download_follows_a_limit_changed_while_it_runs() {
        let var = |n: &str| PathBuf::from(std::env::var(n).expect(n));
        let out = scratch("live-rate");
        let r = Runner::new(Arc::new(|| Ok(false)));
        r.set_tools(Some(Tools { ytdlp: var("MDLD_YTDLP"), ffmpeg_dir: Some(var("MDLD_FFMPEG_DIR")), deno: Some(var("MDLD_DENO")) }));
        r.set_rate(Some(100 * 1024));
        let preset = seeded(true).into_iter().find(|p| p.id == "audio-mp3").unwrap();
        let id = r.submit(Job { url: "https://www.youtube.com/watch?v=aqz-KE-bpKQ".into(), preset, folder: out.clone(), ..job() });
        let begin = Instant::now();
        let mut lifted = false;
        loop {
            let status = r.status(id).unwrap();
            if !status.is_active() {
                assert!(matches!(status, JobStatus::Done(Some(_))), "{status:?}");
                break;
            }
            if let JobStatus::Running(p) = &status {
                eprintln!("{:5.1}s {:?} {:?} KB/s", begin.elapsed().as_secs_f32(), p.fraction, p.speed.map(|b| b / 1024));
            }
            if !lifted && begin.elapsed() > Duration::from_secs(20) {
                eprintln!("--- limit lifted");
                r.set_rate(None);
                lifted = true;
            }
            assert!(begin.elapsed() < Duration::from_secs(240));
            std::thread::sleep(Duration::from_secs(1));
        }
        let _ = fs::remove_dir_all(out);
    }

    #[test]
    fn a_job_without_the_programs_fails_and_a_queued_job_can_be_cancelled() {
        let r = Runner::new(Arc::new(|| Ok(false)));
        let id = r.submit(job());
        let snap = wait_over(&r, 1);
        assert!(matches!(&snap[0].1, JobStatus::Failed(e) if e.contains("not installed")), "{:?}", snap[0].1);
        r.forget(id);
        assert!(r.snapshot().is_empty());
        assert_eq!(r.status(id), None);
    }

    #[test]
    fn a_pause_thaws_a_short_one_and_restarts_after_a_long_one() {
        const NOBODY: u32 = 4_000_000_000;
        let runner = Runner::new(Arc::new(|| Ok(false)));
        assert!(!{ runner.pause(false); runner.is_paused(false) }, "nothing to pause while nothing is active");
        {
            let mut s = lock(&runner.shared);
            s.status.insert(1, JobStatus::Running(Progress::default()));
            s.pids.insert(1, NOBODY);
        }
        runner.pause(false);
        assert!(runner.is_paused(false));
        runner.resume_after(false, std::time::Duration::from_secs(3600));
        assert!(!runner.is_paused(false));
        {
            let s = lock(&runner.shared);
            assert!(s.thawed.contains(&1) && !s.restart.contains(&1), "a short pause thaws");
        }
        lock(&runner.shared).thawed.clear();
        runner.pause(false);
        std::thread::sleep(std::time::Duration::from_millis(5));
        runner.resume_after(false, std::time::Duration::ZERO);
        let s = lock(&runner.shared);
        assert!(s.restart.contains(&1) && !s.thawed.contains(&1), "a long pause starts again");
    }

    #[test]
    fn stop_while_paused_clears_the_pause() {
        let runner = Runner::new(Arc::new(|| Ok(false)));
        lock(&runner.shared).status.insert(1, JobStatus::Queued);
        runner.pause(false);
        assert!(runner.is_paused(false));
        runner.cancel_all();
        assert!(!runner.is_paused(false));
    }

    #[test]
    fn each_list_has_its_own_number_at_once() {
        let dir = scratch("places");
        let ytdlp = slow(&dir);
        let r = Runner::new(Arc::new(|| Ok(false)));
        r.set_tools(Some(Tools { ytdlp, ffmpeg_dir: None, deno: None }));
        r.set_parallel(1);
        let sound = || Job { preset: seeded(true).remove(0), ..job() };
        let ids = [r.submit(job()), r.submit(job()), r.submit(sound()), r.submit(sound())];
        let running = |id: u64| matches!(r.status(id), Some(JobStatus::Running(_)));
        let end = Instant::now() + Duration::from_secs(20);
        while !(running(ids[0]) && running(ids[2])) {
            assert!(Instant::now() < end, "{:?}", r.snapshot());
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(!running(ids[1]) && !running(ids[3]), "one at once in each list: {:?}", r.snapshot());
        let snap = wait_over(&r, 4);
        assert!(snap.iter().all(|(_, s)| matches!(s, JobStatus::Done(_))), "{snap:?}");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn pause_and_stop_of_one_list_leave_the_other_alone() {
        let dir = scratch("lists");
        let ytdlp = slow(&dir);
        let r = Runner::new(Arc::new(|| Ok(false)));
        r.set_tools(Some(Tools { ytdlp, ffmpeg_dir: None, deno: None }));
        r.set_parallel(1);
        let sound = || Job { preset: seeded(true).remove(0), ..job() };
        let (video, waiting) = (r.submit(job()), r.submit(job()));
        let end = Instant::now() + Duration::from_secs(20);
        while !matches!(r.status(video), Some(JobStatus::Running(_))) {
            assert!(Instant::now() < end, "{:?}", r.snapshot());
            std::thread::sleep(Duration::from_millis(20));
        }
        r.pause(false);
        assert!(r.is_paused(false) && !r.is_paused(true));
        // The video's one place is taken by a frozen download: the sound has its own.
        let audio = r.submit(sound());
        while !matches!(r.status(audio), Some(JobStatus::Done(_))) {
            assert!(Instant::now() < end, "{:?}", r.snapshot());
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(matches!(r.status(waiting), Some(JobStatus::Queued)), "{:?}", r.snapshot());
        let second = r.submit(sound());
        r.cancel_list(false);
        assert!(!r.is_paused(false));
        let snap = wait_over(&r, 4);
        let of = |id: u64| snap.iter().find(|(i, _)| *i == id).map(|(_, s)| s.clone());
        assert_eq!(of(video), Some(JobStatus::Cancelled));
        assert_eq!(of(waiting), Some(JobStatus::Cancelled));
        assert!(matches!(of(second), Some(JobStatus::Done(_))), "{snap:?}");
        let _ = fs::remove_dir_all(dir);
    }
}
