//! Progress parsing for the updater.
//!
//! The system image update talks to bootc with `--progress-fd`, which writes
//! JSON lines (one event per line). App updates print plain text with escape
//! codes and carriage returns; this module turns that text into the same
//! structured progress used by the GUI.

use std::collections::{HashSet, VecDeque};
use std::time::{Duration, Instant};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum ParserKind {
    None,
    Flatpak,
    Brew,
    Generic,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct LayerProgress {
    pub(crate) id: String,
    pub(crate) label: String,
    pub(crate) done: u64,
    pub(crate) total: u64,
    pub(crate) completed: bool,
}

impl LayerProgress {
    pub(crate) fn fraction(&self) -> f32 {
        if self.total == 0 {
            if self.completed {
                1.0
            } else {
                0.0
            }
        } else {
            (self.done as f32 / self.total as f32).clamp(0.0, 1.0)
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct TaskProgress {
    pub(crate) task: String,
    pub(crate) title: String,
    pub(crate) percent: Option<f32>,
    pub(crate) bytes_done: u64,
    pub(crate) bytes_total: u64,
    pub(crate) bytes_cached: u64,
    pub(crate) speed_bps: Option<f64>,
    pub(crate) eta_secs: Option<u64>,
    pub(crate) steps_done: u64,
    pub(crate) steps_total: u64,
    pub(crate) layers: Vec<LayerProgress>,
    pub(crate) indeterminate: bool,
}

impl TaskProgress {
    pub(crate) fn preparing(title: &str) -> Self {
        Self {
            title: title.to_string(),
            indeterminate: true,
            ..Self::default()
        }
    }

    pub(crate) fn fraction(&self) -> Option<f32> {
        if let Some(percent) = self.percent {
            Some((percent / 100.0).clamp(0.0, 1.0))
        } else if self.steps_total > 0 {
            Some((self.steps_done as f32 / self.steps_total as f32).clamp(0.0, 1.0))
        } else if self.bytes_total > 0 {
            Some((self.bytes_done as f32 / self.bytes_total as f32).clamp(0.0, 1.0))
        } else {
            None
        }
    }

    pub(crate) fn steps_remaining(&self) -> u64 {
        self.steps_total.saturating_sub(self.steps_done)
    }
}

#[derive(Default)]
struct SpeedMeter {
    samples: VecDeque<(Instant, u64)>,
}

impl SpeedMeter {
    fn reset(&mut self) {
        self.samples.clear();
    }

    /// Add a progress sample and return the transfer speed in bytes per second
    /// over the last few seconds. Returns `None` until there is enough data.
    fn update(&mut self, done: u64, now: Instant) -> Option<f64> {
        match self.samples.back() {
            Some(&(_, last)) if done < last => self.samples.clear(),
            Some(&(_, last)) if done == last => {}
            _ => self.samples.push_back((now, done)),
        }
        while let Some(&(then, _)) = self.samples.front() {
            if now.saturating_duration_since(then) > Duration::from_secs(3) {
                self.samples.pop_front();
            } else {
                break;
            }
        }
        if let (Some(&(t0, b0)), Some(&(t1, b1))) = (self.samples.front(), self.samples.back()) {
            let dt = t1.saturating_duration_since(t0).as_secs_f64();
            if dt >= 0.2 && b1 > b0 {
                return Some((b1 - b0) as f64 / dt);
            }
        }
        None
    }
}

fn eta(done: u64, total: u64, speed: Option<f64>) -> Option<u64> {
    match speed {
        Some(speed) if speed > 1.0 && total > done => {
            Some(((total - done) as f64 / speed).round() as u64)
        }
        _ => None,
    }
}

/// Tracker for the JSON progress stream that `bootc` writes to a file
/// descriptor when started with `--progress-fd`.
pub(crate) struct ProgressTracker {
    meter: SpeedMeter,
    speed_bps: Option<f64>,
    task: String,
    title: String,
    bytes_done: u64,
    bytes_total: u64,
    bytes_cached: u64,
    steps_done: u64,
    steps_total: u64,
    layers: Vec<LayerProgress>,
}

impl ProgressTracker {
    pub(crate) fn new() -> Self {
        Self {
            meter: SpeedMeter::default(),
            speed_bps: None,
            task: String::new(),
            title: String::new(),
            bytes_done: 0,
            bytes_total: 0,
            bytes_cached: 0,
            steps_done: 0,
            steps_total: 0,
            layers: Vec::new(),
        }
    }

    pub(crate) fn feed_json(&mut self, line: &str, now: Instant) -> Option<TaskProgress> {
        let value: serde_json::Value = serde_json::from_str(line.trim()).ok()?;
        let kind = value.get("type").and_then(|v| v.as_str())?;
        let text = |key: &str| {
            value
                .get(key)
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string()
        };
        let num = |key: &str| value.get(key).and_then(|v| v.as_u64()).unwrap_or(0);
        match kind {
            "Start" => None,
            "ProgressBytes" => {
                self.task = text("task");
                self.title = human_title(&self.task, &text("description"));
                self.bytes_done = num("bytes");
                self.bytes_cached = num("bytesCached");
                self.bytes_total = num("bytesTotal");
                self.steps_done = num("steps");
                self.steps_total = num("stepsTotal");
                if let Some(speed) = self.meter.update(self.bytes_done, now) {
                    self.speed_bps = Some(speed);
                }
                self.layers = parse_byte_subtasks(&value);
                Some(self.snapshot())
            }
            "ProgressSteps" => {
                self.task = text("task");
                self.title = human_title(&self.task, &text("description"));
                self.steps_done = num("steps");
                self.steps_total = num("stepsTotal");
                self.bytes_done = 0;
                self.bytes_total = 0;
                self.bytes_cached = 0;
                self.speed_bps = None;
                self.meter.reset();
                self.layers = parse_step_subtasks(&value);
                Some(self.snapshot())
            }
            _ => None,
        }
    }

    fn snapshot(&self) -> TaskProgress {
        let percent = if self.bytes_total > 0 {
            Some(percent_of(self.bytes_done, self.bytes_total))
        } else if self.steps_total > 0 {
            Some(percent_of(self.steps_done, self.steps_total))
        } else {
            None
        };
        let speed = if self.bytes_total > 0 {
            self.speed_bps
        } else {
            None
        };
        TaskProgress {
            task: self.task.clone(),
            title: self.title.clone(),
            percent,
            bytes_done: self.bytes_done,
            bytes_total: self.bytes_total,
            bytes_cached: self.bytes_cached,
            speed_bps: speed,
            eta_secs: if self.bytes_total > 0 {
                eta(self.bytes_done, self.bytes_total, speed)
            } else {
                None
            },
            steps_done: self.steps_done,
            steps_total: self.steps_total,
            layers: self.layers.clone(),
            indeterminate: percent.is_none(),
        }
    }
}

fn percent_of(done: u64, total: u64) -> f32 {
    if total == 0 {
        0.0
    } else {
        ((done as f64 / total as f64) * 100.0).clamp(0.0, 100.0) as f32
    }
}

fn parse_byte_subtasks(value: &serde_json::Value) -> Vec<LayerProgress> {
    let mut layers = Vec::new();
    if let Some(items) = value.get("subtasks").and_then(|v| v.as_array()) {
        for item in items {
            let id = item
                .get("id")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let description = item
                .get("description")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let done = item.get("bytes").and_then(|v| v.as_u64()).unwrap_or(0);
            let total = item
                .get("bytesTotal")
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
            layers.push(LayerProgress {
                label: layer_label(&id, description),
                completed: total > 0 && done >= total,
                id,
                done,
                total,
            });
        }
    }
    layers
}

fn parse_step_subtasks(value: &serde_json::Value) -> Vec<LayerProgress> {
    let mut layers = Vec::new();
    if let Some(items) = value.get("subtasks").and_then(|v| v.as_array()) {
        for item in items {
            let id = item
                .get("id")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let description = item
                .get("description")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let completed = item
                .get("completed")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            layers.push(LayerProgress {
                label: layer_label(&id, description),
                id,
                done: if completed { 1 } else { 0 },
                total: 1,
                completed,
            });
        }
    }
    layers
}

fn human_title(task: &str, description: &str) -> String {
    let description = description.trim();
    if !description.is_empty() {
        return truncate_chars(description, 64);
    }
    let task = task.to_ascii_lowercase();
    let title = if task.contains("pull") || task.contains("download") || task.contains("fetch") {
        "Downloading image"
    } else if task.contains("deploy") {
        "Deploying image"
    } else if task.contains("stag") {
        "Staging deployment"
    } else if task.contains("writ") {
        "Writing deployment"
    } else if task.contains("clean") || task.contains("remov") {
        "Cleaning up"
    } else if task.contains("check")
        || task.contains("import")
        || task.contains("merge")
        || task.contains("export")
    {
        "Preparing deployment"
    } else if task.is_empty() {
        "Updating"
    } else {
        return truncate_chars(&task, 64);
    };
    title.to_string()
}

fn layer_label(id: &str, description: &str) -> String {
    let short = short_id(id);
    if !short.is_empty() {
        return short;
    }
    let description = description.trim();
    if !description.is_empty() {
        return truncate_chars(description, 28);
    }
    "Layer".to_string()
}

fn short_id(id: &str) -> String {
    let id = id.trim();
    if id.is_empty() {
        return String::new();
    }
    let core = id.strip_prefix("sha256:").unwrap_or(id);
    if core.chars().count() > 12 {
        let mut out: String = core.chars().take(12).collect();
        out.push('…');
        out
    } else {
        core.to_string()
    }
}

fn truncate_chars(text: &str, max: usize) -> String {
    let text = text.trim();
    if text.chars().count() <= max {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

/// Remove ANSI escape sequences, backspace overstrikes and stray control
/// characters from a line of terminal output.
pub(crate) fn strip_ansi(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\u{1b}' {
            match chars.peek().copied() {
                Some('[') => {
                    chars.next();
                    for next in chars.by_ref() {
                        if ('@'..='~').contains(&next) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    chars.next();
                    let mut last = '\0';
                    for next in chars.by_ref() {
                        if next == '\u{7}' || (last == '\u{1b}' && next == '\\') {
                            break;
                        }
                        last = next;
                    }
                }
                Some('(') | Some(')') | Some('*') | Some('+') => {
                    chars.next();
                    chars.next();
                }
                Some(_) => {
                    chars.next();
                }
                None => {}
            }
        } else if ch == '\u{8}' {
            out.pop();
        } else if ch.is_control() && ch != '\t' && ch != '\n' && ch != '\r' {
            // Drop other control characters.
        } else {
            out.push(ch);
        }
    }
    out
}

/// Parse a size with a unit, for example `1.2 MB` or `345MiB`. Returns bytes.
pub(crate) fn parse_size(text: &str) -> Option<u64> {
    let text = text
        .trim()
        .trim_matches(|c: char| matches!(c, '(' | ')' | '[' | ']' | ',' | ';' | '|'));
    if text.is_empty() {
        return None;
    }
    let split = text.find(|c: char| !(c.is_ascii_digit() || c == '.' || c == ','))?;
    let (number, unit) = text.split_at(split);
    let number = number.trim().replace(',', "");
    if number.is_empty() {
        return None;
    }
    let value: f64 = number.parse().ok()?;
    if !value.is_finite() || value < 0.0 {
        return None;
    }
    let multiplier: f64 = match unit.trim().to_ascii_lowercase().as_str() {
        "b" | "byte" | "bytes" => 1.0,
        "kb" | "kib" | "k" => 1024.0,
        "mb" | "mib" | "m" => 1024.0 * 1024.0,
        "gb" | "gib" | "g" => 1024.0 * 1024.0 * 1024.0,
        "tb" | "tib" | "t" => 1024.0 * 1024.0 * 1024.0 * 1024.0,
        _ => return None,
    };
    Some((value * multiplier).round() as u64)
}

fn trailing_size(text: &str) -> Option<u64> {
    let cleaned = text.trim_end_matches(|c: char| {
        matches!(c, ' ' | '\t' | '(' | '[' | '|' | ':' | ',' | ';')
    });
    let tokens: Vec<&str> = cleaned.split_whitespace().collect();
    if tokens.is_empty() {
        return None;
    }
    if tokens.len() >= 2 {
        let pair = format!("{} {}", tokens[tokens.len() - 2], tokens[tokens.len() - 1]);
        if let Some(value) = parse_size(&pair) {
            return Some(value);
        }
    }
    parse_size(tokens[tokens.len() - 1])
}

fn leading_size(text: &str) -> Option<u64> {
    let cleaned = text.trim_start_matches(|c: char| {
        matches!(c, ' ' | '\t' | '(' | '[' | '|' | ':' | ';')
    });
    let tokens: Vec<&str> = cleaned.split_whitespace().collect();
    if tokens.is_empty() {
        return None;
    }
    if tokens.len() >= 2 {
        let pair = format!("{} {}", tokens[0], tokens[1]);
        if let Some(value) = parse_size(&pair) {
            return Some(value);
        }
    }
    parse_size(tokens[0])
}

/// Find a `done / total` pair of sizes in a line, for example
/// `Downloading: 1.2 MB / 12.0 MB` or `12.3 MiB/45.6 MiB`.
pub(crate) fn find_size_pair(text: &str) -> Option<(u64, u64)> {
    let bytes = text.as_bytes();
    for (index, &byte) in bytes.iter().enumerate() {
        if byte != b'/' {
            continue;
        }
        let left = &text[..index];
        let right = &text[index + 1..];
        let Some(done) = trailing_size(left) else {
            continue;
        };
        let Some(total) = leading_size(right) else {
            continue;
        };
        if total > 0 && done <= total {
            return Some((done, total));
        }
    }
    None
}

/// Find the last `NN%` value in a line.
pub(crate) fn find_percent(text: &str) -> Option<f32> {
    let bytes = text.as_bytes();
    let mut result = None;
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let mut start = index;
            let mut seen_dot = false;
            while start > 0 {
                let byte = bytes[start - 1];
                if byte.is_ascii_digit() {
                    start -= 1;
                } else if byte == b'.' && !seen_dot {
                    seen_dot = true;
                    start -= 1;
                } else {
                    break;
                }
            }
            if start < index {
                if let Ok(value) = text[start..index].parse::<f32>() {
                    if (0.0..=100.0).contains(&value) {
                        result = Some(value);
                    }
                }
            }
        }
        index += 1;
    }
    result
}

/// Find a transfer speed such as `12.3 MB/s` in a line. Returns bytes/second.
pub(crate) fn find_speed(text: &str) -> Option<f64> {
    let lower = text.to_ascii_lowercase();
    let mut result = None;
    let mut offset = 0usize;
    while let Some(found) = lower[offset..].find("/s") {
        let position = offset + found;
        let after = lower.as_bytes().get(position + 2).copied();
        let boundary = after.map(|c| !c.is_ascii_alphanumeric()).unwrap_or(true);
        if boundary {
            let start = position.saturating_sub(24);
            let window = &lower[start..position];
            if let Some(value) = trailing_size(window) {
                result = Some(value as f64);
            }
        }
        offset = position + 2;
    }
    result
}

/// Find a `done/total` integer pair, for example `[3/10]` or `Updating 1/3`.
pub(crate) fn find_fraction(text: &str) -> Option<(u64, u64)> {
    let bytes = text.as_bytes();
    let mut result = None;
    for (index, &byte) in bytes.iter().enumerate() {
        if byte != b'/' {
            continue;
        }
        let mut start = index;
        while start > 0 && bytes[start - 1].is_ascii_digit() {
            start -= 1;
        }
        let mut end = index + 1;
        while end < bytes.len() && bytes[end].is_ascii_digit() {
            end += 1;
        }
        if start == index || end == index + 1 {
            continue;
        }
        if start > 0 && matches!(bytes[start - 1], b'.' | b':') {
            continue;
        }
        if end < bytes.len() && matches!(bytes[end], b'.' | b':') {
            continue;
        }
        let Ok(done) = text[start..index].parse::<u64>() else {
            continue;
        };
        let Ok(total) = text[index + 1..end].parse::<u64>() else {
            continue;
        };
        if total >= 1 && done <= total && total <= 100_000 {
            result = Some((done, total));
        }
    }
    result
}

fn strip_prefix_ci<'a>(text: &'a str, prefix: &str) -> Option<&'a str> {
    if text.len() >= prefix.len() && text[..prefix.len()].eq_ignore_ascii_case(prefix) {
        Some(&text[prefix.len()..])
    } else {
        None
    }
}

fn short_download_name(target: &str) -> String {
    let target = target.split_whitespace().next().unwrap_or(target);
    let name = target.split('/').next_back().unwrap_or(target);
    let name = name.split('?').next().unwrap_or(name);
    let name = name.split("--").next().unwrap_or(name);
    let name = name.trim_end_matches(".bottle.tar.gz").trim_end_matches(".tar.gz");
    truncate_chars(name, 28)
}

fn parse_flatpak_row(line: &str) -> Option<(u32, bool)> {
    let (done, position) = if let Some(index) = line.find("[✓]") {
        (true, index)
    } else if let Some(index) = line.find("[✗]") {
        (true, index)
    } else if let Some(index) = line.find("[ ]") {
        (false, index)
    } else {
        return None;
    };
    let prefix = line[..position].trim().trim_end_matches('.').trim();
    let index: u32 = prefix.parse().ok()?;
    Some((index, done))
}

fn generic_title(line: &str, lower: &str) -> Option<String> {
    let phase = if lower.contains("nothing to do")
        || lower.contains("already up to date")
        || lower.contains("already up-to-date")
        || lower.contains("is up to date")
    {
        "Everything is up to date"
    } else if lower.contains("downloading")
        || lower.contains("retrieving")
        || lower.contains("fetching")
        || lower.contains("get:")
    {
        "Downloading packages"
    } else if lower.contains("running transaction") || lower.contains("processing") {
        "Applying changes"
    } else if lower.contains("installing")
        || lower.contains("unpacking")
        || lower.contains("setting up")
    {
        "Installing packages"
    } else if lower.contains("upgrading") {
        "Upgrading packages"
    } else if lower.contains("updating")
        || lower.contains("syncing")
        || lower.contains("synchronizing")
        || lower.contains("loading repository")
        || lower.contains("loading package")
        || lower.contains("resolving")
        || lower.contains("checking")
    {
        "Preparing update"
    } else if lower.contains("verifying") {
        "Verifying packages"
    } else if lower.contains("removing") {
        "Removing packages"
    } else if lower.contains("complete") {
        "Finishing up"
    } else {
        return None;
    };
    for keyword in [
        "installing ",
        "upgrading ",
        "unpacking ",
        "setting up ",
        "removing ",
        "downloading ",
        "retrieving ",
    ] {
        if let Some(position) = lower.find(keyword) {
            let tail = strip_progress_tokens(&line[position..]);
            if tail.chars().count() > keyword.len() + 1 {
                return Some(truncate_chars(&tail, 56));
            }
        }
    }
    Some(phase.to_string())
}

fn strip_progress_tokens(text: &str) -> String {
    let mut out: Vec<&str> = Vec::new();
    for token in text.split_whitespace() {
        let only_progress = token.chars().all(|c| {
            matches!(
                c,
                '0'..='9'
                    | '%'
                    | '#'
                    | '['
                    | ']'
                    | '='
                    | '>'
                    | '<'
                    | '|'
                    | '('
                    | ')'
                    | '/'
                    | ':'
                    | '.'
                    | '-'
                    | '_'
                    | '+'
            )
        });
        let looks_like_rate = {
            let lower = token.to_ascii_lowercase();
            lower.ends_with("/s") || lower.contains("ib/s")
        };
        if only_progress || looks_like_rate {
            break;
        }
        out.push(token);
        if out.len() >= 8 {
            break;
        }
    }
    out.join(" ")
}

/// Text parser for commands that do not offer structured progress.
pub(crate) struct LineParser {
    kind: ParserKind,
    progress: TaskProgress,
    last_sent: Option<TaskProgress>,
    meter: SpeedMeter,
    speed_bps: Option<f64>,
    text_percent: Option<f32>,
    text_speed: Option<f64>,
    // Flatpak
    fp_rows_seen: HashSet<u32>,
    fp_rows_done: HashSet<u32>,
    fp_count_mode: bool,
    // Brew
    brew_total: Option<u64>,
    brew_done: u64,
    brew_current: Option<String>,
    brew_item_percent: Option<f32>,
}

impl LineParser {
    pub(crate) fn new(kind: ParserKind, hint: &str) -> Self {
        Self {
            kind,
            progress: TaskProgress::preparing(hint),
            last_sent: None,
            meter: SpeedMeter::default(),
            speed_bps: None,
            text_percent: None,
            text_speed: None,
            fp_rows_seen: HashSet::new(),
            fp_rows_done: HashSet::new(),
            fp_count_mode: false,
            brew_total: None,
            brew_done: 0,
            brew_current: None,
            brew_item_percent: None,
        }
    }

    pub(crate) fn feed(&mut self, raw: &str) -> Option<TaskProgress> {
        let line = raw.trim();
        if line.is_empty() {
            return None;
        }
        let now = Instant::now();
        let changed = match self.kind {
            ParserKind::Flatpak => self.feed_flatpak(line, now),
            ParserKind::Brew => self.feed_brew(line, now),
            ParserKind::Generic => self.feed_generic(line, now),
            ParserKind::None => false,
        };
        if !changed {
            return None;
        }
        self.progress.indeterminate = self.progress.fraction().is_none();
        if self.last_sent.as_ref() == Some(&self.progress) {
            return None;
        }
        self.last_sent = Some(self.progress.clone());
        Some(self.progress.clone())
    }

    fn set_title(&mut self, title: &str) -> bool {
        let title = truncate_chars(title, 64);
        if title.is_empty() || self.progress.title == title {
            return false;
        }
        self.progress.title = title;
        true
    }

    fn feed_flatpak(&mut self, line: &str, now: Instant) -> bool {
        let lower = line.to_ascii_lowercase();
        if lower.starts_with("looking for updates") {
            return self.set_title("Looking for updates");
        }
        if let Some(rest) = strip_prefix_ci(line, "Downloading:") {
            self.set_title("Downloading apps");
            let rest = rest.trim();
            if let Some((done, total)) = find_size_pair(rest) {
                if total > 0 {
                    let done = done.min(total);
                    if self.progress.bytes_done == done && self.progress.bytes_total == total {
                        return false;
                    }
                    self.progress.bytes_done = done;
                    self.progress.bytes_total = total;
                    self.progress.percent = Some(percent_of(done, total));
                    if let Some(speed) = self.meter.update(done, now) {
                        self.speed_bps = Some(speed);
                    }
                    self.progress.speed_bps = self.speed_bps;
                    self.progress.eta_secs = eta(done, total, self.speed_bps);
                    self.text_percent = None;
                    return true;
                }
            }
            if let Some(percent) = find_percent(rest) {
                self.progress.bytes_total = 0;
                if self.text_percent != Some(percent) {
                    self.text_percent = Some(percent);
                    self.progress.percent = Some(percent);
                    return true;
                }
            }
            return false;
        }
        if lower.starts_with("updating ") || lower.starts_with("installing ") || lower.starts_with("uninstalling ") {
            let has_count = line
                .split_whitespace()
                .nth(1)
                .map(|word| find_fraction(word).is_some())
                .unwrap_or(false);
            if has_count {
                if let Some((done, total)) = find_fraction(line) {
                    let done = done.min(total);
                    self.progress.steps_done = done;
                    self.progress.steps_total = total;
                    self.progress.percent = Some(percent_of(done, total));
                    self.progress.bytes_done = 0;
                    self.progress.bytes_total = 0;
                    self.progress.speed_bps = None;
                    self.progress.eta_secs = None;
                    self.speed_bps = None;
                    self.meter.reset();
                    self.text_percent = None;
                    self.fp_count_mode = true;
                    let title = if lower.starts_with("updating") {
                        "Updating apps"
                    } else if lower.starts_with("installing") {
                        "Installing apps"
                    } else {
                        "Uninstalling apps"
                    };
                    self.set_title(title);
                    return true;
                }
            }
            return self.set_title(&truncate_chars(line, 56));
        }
        if lower.starts_with("downloading files:") {
            if let Some((done, total)) = find_fraction(line) {
                if total > 0 && done <= total {
                    if self.progress.steps_done == done && self.progress.steps_total == total {
                        return false;
                    }
                    self.progress.steps_done = done.min(total);
                    self.progress.steps_total = total;
                    self.progress.percent = Some(percent_of(done.min(total), total));
                    self.progress.bytes_total = 0;
                    self.fp_count_mode = true;
                    self.set_title("Downloading apps");
                    return true;
                }
            }
            return false;
        }
        if let Some((index, done)) = parse_flatpak_row(line) {
            self.fp_rows_seen.insert(index);
            if done {
                self.fp_rows_done.insert(index);
            }
            let total = self.fp_rows_seen.iter().copied().max().unwrap_or(0) as u64;
            let finished = self.fp_rows_done.len() as u64;
            if total > 0
                && !self.fp_count_mode
                && self.progress.bytes_total == 0
                && (self.progress.steps_total != total
                    || self.progress.steps_done != finished.min(total))
            {
                self.progress.steps_total = total;
                self.progress.steps_done = finished.min(total);
                self.progress.percent = Some(percent_of(finished.min(total), total));
                self.set_title("Updating apps");
                return true;
            }
        }
        false
    }

    fn feed_brew(&mut self, line: &str, _now: Instant) -> bool {
        let lower = line.to_ascii_lowercase();
        if let Some(rest) = line.strip_prefix("==> ") {
            let rest = rest.trim();
            let lrest = rest.to_ascii_lowercase();
            if lrest.starts_with("upgrading ") {
                let after = rest["upgrading ".len()..].trim();
                if lrest.contains("outdated") {
                    if let Some(count) = after
                        .split_whitespace()
                        .next()
                        .and_then(|word| word.parse::<u64>().ok())
                    {
                        self.brew_total = Some(count);
                        self.brew_done = 0;
                        self.brew_current = None;
                        self.brew_item_percent = None;
                    }
                    self.set_title("Upgrading packages");
                    self.apply_brew();
                    return true;
                }
                let name = after
                    .split_whitespace()
                    .next()
                    .unwrap_or("")
                    .trim_end_matches(':')
                    .to_string();
                if !name.is_empty() {
                    if self.brew_current.is_some() {
                        self.brew_done += 1;
                    }
                    self.brew_current = Some(name.clone());
                    self.brew_item_percent = None;
                    self.set_title(&format!("Upgrading {name}"));
                    self.apply_brew();
                    return true;
                }
            }
            if lrest.starts_with("downloading ") {
                let target = rest["downloading ".len()..].trim();
                let name = self
                    .brew_current
                    .clone()
                    .unwrap_or_else(|| short_download_name(target));
                self.brew_item_percent = None;
                self.set_title(&format!("Downloading {name}"));
                self.apply_brew();
                return true;
            }
            if lrest.starts_with("pouring ") {
                let target = rest["pouring ".len()..].trim();
                let name = target
                    .split_whitespace()
                    .next()
                    .unwrap_or("")
                    .split("--")
                    .next()
                    .unwrap_or("");
                if name.is_empty() {
                    self.set_title(&truncate_chars(rest, 56));
                } else {
                    self.set_title(&format!("Installing {name}"));
                }
                self.apply_brew();
                return true;
            }
            if lrest.starts_with("updating homebrew")
                || lrest.starts_with("updating...")
                || lrest.starts_with("homebrew updated")
                || lrest.starts_with("fetching ")
                || lrest.starts_with("installing ")
                || lrest.starts_with("removing ")
                || lrest.starts_with("cleaning ")
                || lrest.starts_with("autoremoving")
                || lrest.starts_with("purging")
            {
                self.set_title(&truncate_chars(rest, 56));
                self.apply_brew();
                return true;
            }
        }
        if line.contains('%') {
            if let Some(percent) = find_percent(line) {
                let bar_like =
                    line.starts_with('#') || line.contains("###") || lower.contains("download");
                if bar_like && self.brew_item_percent != Some(percent) {
                    self.brew_item_percent = Some(percent);
                    self.apply_brew();
                    return true;
                }
            }
        }
        false
    }

    fn apply_brew(&mut self) {
        if let Some(total) = self.brew_total {
            let done = self.brew_done.min(total);
            self.progress.steps_done = done;
            self.progress.steps_total = total;
            let frac = (done as f32 + self.brew_item_percent.unwrap_or(0.0) / 100.0)
                .min(total as f32)
                / total as f32;
            self.progress.percent = Some(frac * 100.0);
            self.progress.bytes_total = 0;
            self.progress.bytes_done = 0;
            self.progress.speed_bps = None;
            self.progress.eta_secs = None;
        }
    }

    fn feed_generic(&mut self, line: &str, now: Instant) -> bool {
        let lower = line.to_ascii_lowercase();
        let mut changed = false;
        if let Some(title) = generic_title(line, &lower) {
            if self.progress.title != title {
                let is_download = title.to_ascii_lowercase().contains("download");
                if !is_download && self.progress.bytes_total > 0 {
                    self.progress.bytes_done = 0;
                    self.progress.bytes_total = 0;
                    self.speed_bps = None;
                    self.meter.reset();
                }
                if !is_download {
                    self.text_percent = None;
                }
                self.progress.title = title;
                changed = true;
            }
        }
        let progress_context = [
            "downloading",
            "installing",
            "upgrading",
            "updating",
            "removing",
            "unpacking",
            "setting up",
            "processing",
            "retrieving",
            "verifying",
            "resolving",
            "loading repository",
            "loading package",
            "running transaction",
            "running scriptlet",
            "checking",
            "syncing",
            "synchronizing",
            "progress",
            "complete",
            "downloaded",
            "fetched",
            "transaction",
            "get:",
        ]
        .iter()
        .any(|keyword| lower.contains(keyword))
            || lower.trim_start().starts_with('[');
        if progress_context {
            if let Some((done, total)) = find_fraction(line) {
                if total >= 1 && done <= total {
                    if self.progress.steps_done != done || self.progress.steps_total != total {
                        self.progress.steps_done = done;
                        self.progress.steps_total = total;
                        changed = true;
                    }
                }
            }
        }
        if let Some(percent) = find_percent(line) {
            if self.text_percent != Some(percent) {
                self.text_percent = Some(percent);
                changed = true;
            }
        }
        let mentions_sizes = lower.contains("download")
            || lower.contains("fetch")
            || lower.contains("retriev")
            || lower.contains("mib")
            || lower.contains("mb")
            || lower.contains("kib")
            || lower.contains("kb");
        if mentions_sizes {
            if let Some((done, total)) = find_size_pair(line) {
                if total > 0 && done <= total {
                    if let Some(speed) = self.meter.update(done, now) {
                        self.speed_bps = Some(speed);
                    }
                    if self.progress.bytes_done != done || self.progress.bytes_total != total {
                        self.progress.bytes_done = done;
                        self.progress.bytes_total = total;
                        changed = true;
                    }
                }
            }
        }
        if let Some(rate) = find_speed(line) {
            if self.text_speed != Some(rate) {
                self.text_speed = Some(rate);
                changed = true;
            }
        }
        if !changed {
            return false;
        }
        self.progress.percent = if self.progress.bytes_total > 0 {
            Some(percent_of(self.progress.bytes_done, self.progress.bytes_total))
        } else if self.progress.steps_total > 0 {
            Some(percent_of(self.progress.steps_done, self.progress.steps_total))
        } else {
            self.text_percent
        };
        let speed = if self.progress.bytes_total > 0 {
            self.speed_bps.or(self.text_speed)
        } else {
            self.text_speed
        };
        self.progress.speed_bps = speed;
        self.progress.eta_secs = if self.progress.bytes_total > 0 {
            eta(self.progress.bytes_done, self.progress.bytes_total, speed)
        } else {
            None
        };
        true
    }
}

pub(crate) fn format_bytes(bytes: u64) -> String {
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let units = ["KB", "MB", "GB", "TB"];
    let mut value = bytes as f64 / 1024.0;
    let mut index = 0;
    while value >= 1024.0 && index < units.len() - 1 {
        value /= 1024.0;
        index += 1;
    }
    if value >= 100.0 {
        format!("{value:.0} {}", units[index])
    } else if value >= 10.0 {
        format!("{value:.1} {}", units[index])
    } else {
        format!("{value:.2} {}", units[index])
    }
}

pub(crate) fn format_speed(speed_bps: f64) -> String {
    if !speed_bps.is_finite() || speed_bps <= 0.0 {
        return "0 B/s".to_string();
    }
    format!("{}/s", format_bytes(speed_bps.round() as u64))
}

pub(crate) fn format_eta(seconds: u64) -> String {
    if seconds < 60 {
        format!("{seconds}s")
    } else if seconds < 3600 {
        format!("{}m {:02}s", seconds / 60, seconds % 60)
    } else {
        format!("{}h {:02}m", seconds / 3600, (seconds % 3600) / 60)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_ansi_sequences() {
        assert_eq!(strip_ansi("\x1b[32mready\x1b[0m"), "ready");
        assert_eq!(strip_ansi("\x1b[2K\x1b[1G75%"), "75%");
        assert_eq!(strip_ansi("plain"), "plain");
    }

    #[test]
    fn parses_sizes_percent_and_speed() {
        assert_eq!(parse_size("1.5 MB"), Some(1572864));
        assert_eq!(parse_size("512kB"), Some(524288));
        assert_eq!(parse_size("45%"), None);
        assert_eq!(find_percent("Downloading 42.5% done"), Some(42.5));
        assert_eq!(find_speed("at 2.0 MiB/s"), Some(2.0 * 1024.0 * 1024.0));
        assert_eq!(find_size_pair("Downloading: 1.2 MB / 12.0 MB"), Some((1258291, 12582912)));
        assert_eq!(find_fraction("[3/10] Upgrading foo"), Some((3, 10)));
    }

    #[test]
    fn formats_sizes_speeds_and_times() {
        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(1536), "1.50 KB");
        assert_eq!(format_bytes(5 * 1024 * 1024), "5.00 MB");
        assert_eq!(format_speed(10.0 * 1024.0 * 1024.0), "10.0 MB/s");
        assert_eq!(format_eta(45), "45s");
        assert_eq!(format_eta(125), "2m 05s");
        assert_eq!(format_eta(3725), "1h 02m");
    }

    #[test]
    fn tracker_reads_bootc_bytes_events() {
        let mut tracker = ProgressTracker::new();
        let t0 = Instant::now();
        let first = r#"{"type":"ProgressBytes","task":"pulling","description":"Pulling image","id":"ghcr.io/5aether/alyss:stable","bytesCached":1048576,"bytes":1048576,"bytesTotal":10485760,"stepsCached":1,"steps":1,"stepsTotal":10,"subtasks":[{"subtask":"ostree_chunk","description":"OSTree Chunk:","id":"sha256:abcdef0123456789","bytesCached":0,"bytes":524288,"bytesTotal":1048576}]}"#;
        let p = tracker.feed_json(first, t0).unwrap();
        assert_eq!(p.title, "Pulling image");
        assert_eq!(p.steps_total, 10);
        assert_eq!(p.steps_done, 1);
        assert_eq!(p.bytes_total, 10485760);
        assert_eq!(p.bytes_cached, 1048576);
        assert_eq!(p.layers.len(), 1);
        assert_eq!(p.layers[0].label, "abcdef012345…");
        assert!((p.percent.unwrap() - 10.0).abs() < 0.01);
        assert!(p.speed_bps.is_none());

        let second = r#"{"type":"ProgressBytes","task":"pulling","description":"Pulling image","id":"ghcr.io/5aether/alyss:stable","bytesCached":1048576,"bytes":5242880,"bytesTotal":10485760,"stepsCached":1,"steps":5,"stepsTotal":10,"subtasks":[]}"#;
        let p = tracker.feed_json(second, t0 + Duration::from_secs(1)).unwrap();
        assert_eq!(p.steps_done, 5);
        assert_eq!(p.steps_remaining(), 5);
        assert!((p.percent.unwrap() - 50.0).abs() < 0.01);
        let speed = p.speed_bps.unwrap();
        assert!((speed - 4194304.0).abs() < 1000.0);
        assert_eq!(p.eta_secs, Some(1));
    }

    #[test]
    fn tracker_reads_bootc_steps_events() {
        let mut tracker = ProgressTracker::new();
        let now = Instant::now();
        let line = r#"{"type":"ProgressSteps","task":"writing","description":"Writing objects","id":"deploy","stepsCached":0,"steps":2,"stepsTotal":4,"subtasks":[{"subtask":"ostree_chunk","description":"Object","id":"sha256:0011223344556677","completed":true}]}"#;
        let p = tracker.feed_json(line, now).unwrap();
        assert_eq!(p.title, "Writing objects");
        assert_eq!(p.steps_done, 2);
        assert_eq!(p.steps_total, 4);
        assert!((p.percent.unwrap() - 50.0).abs() < 0.01);
        assert_eq!(p.layers.len(), 1);
        assert!(p.layers[0].completed);
        assert!(tracker.feed_json(r#"{"type":"Start","version":"1.0"}"#, now).is_none());
    }

    #[test]
    fn flatpak_parser_reads_download_and_counts() {
        let mut parser = LineParser::new(ParserKind::Flatpak, "Updating apps");
        assert!(parser.feed("Looking for updates…").is_some());
        let p = parser.feed("Downloading: 1.2 MB/12.0 MB").unwrap();
        assert_eq!(p.bytes_total, 12 * 1024 * 1024);
        assert!(p.percent.is_some());
        let p = parser.feed("Updating 1/3").unwrap();
        assert_eq!(p.steps_done, 1);
        assert_eq!(p.steps_total, 3);
        assert_eq!(p.title, "Updating apps");
        let p = parser.feed("Updating 2/3").unwrap();
        assert_eq!(p.steps_done, 2);
        assert!(p.percent.unwrap() > 66.0 && p.percent.unwrap() < 67.0);

        let mut rows = LineParser::new(ParserKind::Flatpak, "Updating apps");
        let p = rows
            .feed(" 2. [✓] org.example.App  stable  u  flathub  1.0 MB / 1.0 MB")
            .unwrap();
        assert_eq!(p.steps_total, 2);
        assert_eq!(p.steps_done, 1);
    }

    #[test]
    fn brew_parser_counts_packages() {
        let mut parser = LineParser::new(ParserKind::Brew, "Upgrading packages");
        parser.feed("==> Upgrading 2 outdated packages:");
        let p = parser.feed("==> Upgrading foo 1.0 -> 1.1").unwrap();
        assert_eq!(p.title, "Upgrading foo");
        assert_eq!(p.steps_total, 2);
        assert_eq!(p.steps_done, 0);
        let p = parser.feed("==> Pouring foo--1.1.bottle.tar.gz").unwrap();
        assert_eq!(p.title, "Installing foo");
        let p = parser.feed("==> Upgrading bar 2.0 -> 2.1").unwrap();
        assert_eq!(p.steps_done, 1);
        assert_eq!(p.steps_total, 2);
        assert!((p.percent.unwrap() - 50.0).abs() < 0.01);
    }

    #[test]
    fn generic_parser_reads_dnf_style_progress() {
        let mut parser = LineParser::new(ParserKind::Generic, "Updating container packages");
        parser.feed("Updating and loading repositories:");
        let p = parser.feed("Downloading packages:").unwrap();
        assert!(p.title.to_ascii_lowercase().contains("download"));
        let p = parser.feed("[2/5] Upgrading foo-1.2.x86_64.rpm 45% | 1.2 MiB/s").unwrap();
        assert_eq!(p.steps_done, 2);
        assert_eq!(p.steps_total, 5);
        assert_eq!(p.title, "Upgrading foo-1.2.x86_64.rpm");
        assert!(p.speed_bps.is_some());
    }
}
