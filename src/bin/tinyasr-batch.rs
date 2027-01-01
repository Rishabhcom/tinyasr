use std::collections::HashSet;
use std::env;
use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::Instant;

// Ensure Cargo links the tinyasr library crate into this binary
use tinyasr as _;

unsafe extern "C" {
    fn tinyasr_version() -> u32;
    fn tinyasr_load_file(
        asr_path: *const c_char,
        vad_path: *const c_char,
        err: *mut c_char,
        err_len: usize,
    ) -> *mut c_void;
    fn tinyasr_set_para_file(
        m: *mut c_void,
        para_path: *const c_char,
        err: *mut c_char,
        err_len: usize,
    ) -> c_int;
    fn tinyasr_set_threads(m: *mut c_void, threads: u32);
    fn tinyasr_free(m: *mut c_void);
    fn tinyasr_file_new(
        m: *mut c_void,
        lang: *const c_char,
        beam: u32,
        err: *mut c_char,
        err_len: usize,
    ) -> *mut c_void;
    fn tinyasr_file_push(f: *mut c_void, samples: *const f32, n: usize);
    fn tinyasr_file_next(f: *mut c_void) -> *const c_char;
    fn tinyasr_file_finish(f: *mut c_void);
    fn tinyasr_file_free(f: *mut c_void);
}

const DEFAULT_FALLBACK_DIR: &str = r"C:\Program Files (External)\tinyasr";

const MEDIA_EXTS: &[&str] = &[
    "mp4", "mkv", "avi", "mov", "flv", "webm", "wmv", "m4v", "ts",
    "mp3", "m4a", "wav", "flac", "ogg", "aac", "wma", "opus",
];

#[derive(Clone, Copy, PartialEq, Eq)]
enum MergeMode {
    Auto,
    Always,
    Separate,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TimestampMode {
    Para,
    Seg,
    Srt,
    None,
}

impl TimestampMode {
    fn as_str(self) -> &'static str {
        match self {
            Self::Para => "para",
            Self::Seg => "seg",
            Self::Srt => "srt",
            Self::None => "none",
        }
    }

    fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "para" | "paragraph" | "paragraphs" | "1" | "true" | "on" => Some(Self::Para),
            "seg" | "segment" | "segments" | "line" | "lines" => Some(Self::Seg),
            "srt" | "sub" | "subtitle" => Some(Self::Srt),
            "none" | "off" | "0" | "false" => Some(Self::None),
            _ => None,
        }
    }
}

struct Config {
    models_dir: Option<PathBuf>,
    ffmpeg: String,
    language: String,
    threads: u32,
    beam: u32,
    paragraphs: bool,
    timestamps: TimestampMode,
    merge: MergeMode,
    skip_existing: bool,
    self_test: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            models_dir: None,
            ffmpeg: "ffmpeg".to_string(),
            language: "hi".to_string(),
            threads: 6,
            beam: 0,
            paragraphs: true,
            timestamps: TimestampMode::Para,
            merge: MergeMode::Auto,
            skip_existing: true,
            self_test: false,
        }
    }
}

struct Word {
    text: String,
    start: f64,
    end: f64,
    join: bool,
}

fn is_newline_word(w: &Word) -> bool {
    !w.text.is_empty() && w.text.chars().all(|c| c == '\n' || c == '\r')
}

fn model_for_lang(lang: &str) -> Option<&'static str> {
    match lang.to_ascii_lowercase().as_str() {
        "hi" | "hi-deva" | "mr" | "ur" => Some("hi-mr-ur.tzf"),
        "en" | "ru" | "uk" => Some("en-ru-uk.tzf"),
        _ => None,
    }
}

fn read_c_err(buf: &[u8]) -> String {
    let len = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    String::from_utf8_lossy(&buf[..len]).into_owned()
}

fn path_to_cstring(p: &Path) -> Result<CString, String> {
    let s = p.to_string_lossy();
    CString::new(s.as_ref()).map_err(|_| format!("Path contains NUL byte: {}", s))
}

// ==========================================
//         ZERO-DEPENDENCY JSON PARSER
// ==========================================

struct JsonParser<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> JsonParser<'a> {
    fn new(s: &'a str) -> Self {
        Self { bytes: s.as_bytes(), pos: 0 }
    }

    fn skip_ws(&mut self) {
        while self.pos < self.bytes.len() && self.bytes[self.pos].is_ascii_whitespace() {
            self.pos += 1;
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn parse_hex4(&mut self) -> Option<u16> {
        if self.pos + 4 > self.bytes.len() {
            return None;
        }
        let s = std::str::from_utf8(&self.bytes[self.pos..self.pos + 4]).ok()?;
        let v = u16::from_str_radix(s, 16).ok()?;
        self.pos += 4;
        Some(v)
    }

    fn parse_string(&mut self) -> Option<String> {
        self.skip_ws();
        if self.peek()? != b'"' {
            return None;
        }
        self.pos += 1;
        let mut out = String::new();
        while self.pos < self.bytes.len() {
            let b = self.bytes[self.pos];
            if b == b'"' {
                self.pos += 1;
                return Some(out);
            }
            if b == b'\\' {
                self.pos += 1;
                let esc = *self.bytes.get(self.pos)?;
                self.pos += 1;
                match esc {
                    b'"' => out.push('"'),
                    b'\\' => out.push('\\'),
                    b'/' => out.push('/'),
                    b'b' => out.push('\u{0008}'),
                    b'f' => out.push('\u{000C}'),
                    b'n' => out.push('\n'),
                    b'r' => out.push('\r'),
                    b't' => out.push('\t'),
                    b'u' => {
                        let code = self.parse_hex4()?;
                        if (0xD800..=0xDBFF).contains(&code)
                            && self.pos + 2 <= self.bytes.len()
                            && self.bytes[self.pos] == b'\\'
                            && self.bytes[self.pos + 1] == b'u'
                        {
                            self.pos += 2;
                            let low = self.parse_hex4()?;
                            let cp = 0x10000
                                + (((code as u32 - 0xD800) << 10) | (low as u32 - 0xDC00));
                            if let Some(ch) = char::from_u32(cp) {
                                out.push(ch);
                            }
                        } else if let Some(ch) = char::from_u32(code as u32) {
                            out.push(ch);
                        }
                    }
                    other => out.push(other as char),
                }
            } else {
                let start = self.pos;
                while self.pos < self.bytes.len()
                    && self.bytes[self.pos] != b'"'
                    && self.bytes[self.pos] != b'\\'
                {
                    self.pos += 1;
                }
                if let Ok(chunk) = std::str::from_utf8(&self.bytes[start..self.pos]) {
                    out.push_str(chunk);
                }
            }
        }
        None
    }

    fn parse_bool(&mut self) -> Option<bool> {
        self.skip_ws();
        if self.bytes[self.pos..].starts_with(b"true") {
            self.pos += 4;
            Some(true)
        } else if self.bytes[self.pos..].starts_with(b"false") {
            self.pos += 5;
            Some(false)
        } else {
            None
        }
    }

    fn parse_f64(&mut self) -> Option<f64> {
        self.skip_ws();
        let start = self.pos;
        while self.pos < self.bytes.len() {
            let b = self.bytes[self.pos];
            if b.is_ascii_digit() || matches!(b, b'-' | b'+' | b'.' | b'e' | b'E') {
                self.pos += 1;
            } else {
                break;
            }
        }
        if self.pos == start {
            return None;
        }
        match std::str::from_utf8(&self.bytes[start..self.pos])
            .ok()
            .and_then(|s| s.parse::<f64>().ok())
        {
            Some(v) => Some(v),
            None => {
                self.pos = start;
                None
            }
        }
    }

    fn skip_value(&mut self) {
        self.skip_ws();
        match self.peek() {
            Some(b'"') => {
                let _ = self.parse_string();
            }
            Some(b'{') => {
                self.pos += 1;
                loop {
                    self.skip_ws();
                    if self.peek() == Some(b'}') {
                        self.pos += 1;
                        break;
                    }
                    if self.parse_string().is_none() {
                        break;
                    }
                    self.skip_ws();
                    if self.peek() == Some(b':') {
                        self.pos += 1;
                    }
                    self.skip_value();
                    self.skip_ws();
                    if self.peek() == Some(b',') {
                        self.pos += 1;
                    }
                }
            }
            Some(b'[') => {
                self.pos += 1;
                loop {
                    self.skip_ws();
                    if self.peek() == Some(b']') {
                        self.pos += 1;
                        break;
                    }
                    let before = self.pos;
                    self.skip_value();
                    self.skip_ws();
                    if self.peek() == Some(b',') {
                        self.pos += 1;
                    } else if self.pos == before {
                        break;
                    }
                }
            }
            Some(_) => {
                while self.pos < self.bytes.len() {
                    let b = self.bytes[self.pos];
                    if b == b',' || b == b'}' || b == b']' || b.is_ascii_whitespace() {
                        break;
                    }
                    self.pos += 1;
                }
            }
            None => {}
        }
    }

    fn parse_words(&mut self) -> Vec<Word> {
        let mut words = Vec::new();
        self.skip_ws();
        if self.peek() != Some(b'[') {
            return words;
        }
        self.pos += 1;
        loop {
            self.skip_ws();
            if self.peek() == Some(b']') || self.peek().is_none() {
                break;
            }
            if self.peek() == Some(b'{') {
                self.pos += 1;
                let mut text = String::new();
                let mut start = 0.0f64;
                let mut end = 0.0f64;
                let mut join = false;
                loop {
                    self.skip_ws();
                    if self.peek() == Some(b'}') || self.peek().is_none() {
                        if self.peek() == Some(b'}') {
                            self.pos += 1;
                        }
                        break;
                    }
                    let Some(key) = self.parse_string() else {
                        break;
                    };
                    self.skip_ws();
                    if self.peek() == Some(b':') {
                        self.pos += 1;
                    }
                    match key.as_str() {
                        "text" => {
                            if let Some(val) = self.parse_string() {
                                text = val;
                            } else {
                                self.skip_value();
                            }
                        }
                        "start" => {
                            if let Some(val) = self.parse_f64() {
                                start = val;
                            } else {
                                self.skip_value();
                            }
                        }
                        "end" => {
                            if let Some(val) = self.parse_f64() {
                                end = val;
                            } else {
                                self.skip_value();
                            }
                        }
                        "join" => {
                            if let Some(val) = self.parse_bool() {
                                join = val;
                            } else {
                                self.skip_value();
                            }
                        }
                        _ => self.skip_value(),
                    }
                    self.skip_ws();
                    if self.peek() == Some(b',') {
                        self.pos += 1;
                    }
                }
                if !text.is_empty() {
                    words.push(Word { text, start, end, join });
                }
            } else {
                self.skip_value();
            }
            self.skip_ws();
            if self.peek() == Some(b',') {
                self.pos += 1;
            }
        }
        words
    }
}

// ==========================================
//         TRANSCRIPT FORMATTERS
// ==========================================

fn format_time(seconds: f64) -> String {
    let s = seconds.max(0.0) as u64;
    let h = s / 3600;
    let m = (s % 3600) / 60;
    let sec = s % 60;
    if h > 0 {
        format!("{h}:{m:02}:{sec:02}")
    } else {
        format!("{m:02}:{sec:02}")
    }
}

fn format_srt_time(seconds: f64) -> String {
    let total_ms = (seconds.max(0.0) * 1000.0).round() as u64;
    let ms = total_ms % 1000;
    let total_s = total_ms / 1000;
    let h = total_s / 3600;
    let m = (total_s % 3600) / 60;
    let s = total_s % 60;
    format!("{h:02}:{m:02}:{s:02},{ms:03}")
}

fn join_words(words: &[&Word]) -> String {
    let mut s = String::new();
    for w in words {
        if w.join || s.is_empty() {
            s.push_str(&w.text);
        } else {
            s.push(' ');
            s.push_str(&w.text);
        }
    }
    s
}

fn format_transcript(chunks: &[Vec<Word>], mode: TimestampMode) -> String {
    match mode {
        TimestampMode::None => {
            let mut out = String::new();
            for chunk in chunks {
                for w in chunk {
                    if w.join || is_newline_word(w) || out.is_empty() || out.ends_with('\n') {
                        out.push_str(&w.text);
                    } else {
                        out.push(' ');
                        out.push_str(&w.text);
                    }
                }
            }
            out.trim().to_string()
        }
        TimestampMode::Para => {
            let mut out = String::new();
            let mut pending_break = String::new();
            let mut at_line_start = true;

            for chunk in chunks {
                for w in chunk {
                    if is_newline_word(w) {
                        if !out.is_empty() {
                            if w.text.len() > pending_break.len() {
                                pending_break = w.text.clone();
                            }
                            at_line_start = true;
                        }
                        continue;
                    }
                    if at_line_start {
                        if !out.is_empty() {
                            if pending_break.is_empty() {
                                out.push('\n');
                            } else {
                                out.push_str(&pending_break);
                            }
                        }
                        pending_break.clear();
                        out.push_str(&format!("[{}] ", format_time(w.start)));
                        out.push_str(&w.text);
                        at_line_start = false;
                    } else {
                        if !w.join {
                            out.push(' ');
                        }
                        out.push_str(&w.text);
                    }
                }
            }
            out.trim().to_string()
        }
        TimestampMode::Seg => {
            let mut lines = Vec::new();
            for chunk in chunks {
                let mut sub: Vec<&Word> = Vec::new();
                for w in chunk {
                    if is_newline_word(w) {
                        if !sub.is_empty() {
                            let start = sub[0].start;
                            let end = sub[sub.len() - 1].end.max(start);
                            lines.push(format!(
                                "[{} - {}] {}",
                                format_time(start),
                                format_time(end),
                                join_words(&sub)
                            ));
                            sub.clear();
                        }
                    } else {
                        sub.push(w);
                    }
                }
                if !sub.is_empty() {
                    let start = sub[0].start;
                    let end = sub[sub.len() - 1].end.max(start);
                    lines.push(format!(
                        "[{} - {}] {}",
                        format_time(start),
                        format_time(end),
                        join_words(&sub)
                    ));
                }
            }
            lines.join("\n")
        }
        TimestampMode::Srt => {
            let mut cues: Vec<String> = Vec::new();
            let mut cur: Vec<&Word> = Vec::new();
            let mut cur_chars: usize = 0;

            let mut flush_cue = |cur: &mut Vec<&Word>, cur_chars: &mut usize| {
                if cur.is_empty() {
                    return;
                }
                let idx = cues.len() + 1;
                let start = cur[0].start;
                let mut end = cur[cur.len() - 1].end;
                if end <= start {
                    end = start + 0.1;
                }
                cues.push(format!(
                    "{idx}\n{} --> {}\n{}",
                    format_srt_time(start),
                    format_srt_time(end),
                    join_words(cur)
                ));
                cur.clear();
                *cur_chars = 0;
            };

            for chunk in chunks {
                for w in chunk {
                    if is_newline_word(w) {
                        flush_cue(&mut cur, &mut cur_chars);
                        continue;
                    }
                    if let Some(prev) = cur.last() {
                        let gap = w.start - prev.end;
                        let next_len = cur_chars + w.text.chars().count() + usize::from(!w.join);
                        if gap > 0.8 || cur.len() >= 14 || next_len > 84 {
                            flush_cue(&mut cur, &mut cur_chars);
                        }
                    }
                    cur_chars += w.text.chars().count() + usize::from(!cur.is_empty() && !w.join);
                    cur.push(w);

                    let ends_sentence = w.text.ends_with(['.', '?', '!', '।']);
                    if ends_sentence && cur.len() >= 6 {
                        flush_cue(&mut cur, &mut cur_chars);
                    }
                }
            }
            flush_cue(&mut cur, &mut cur_chars);
            cues.join("\n\n")
        }
    }
}

// ==========================================
//             TINYASR WRAPPER
// ==========================================

struct TinyAsr {
    models: *mut c_void,
}

struct FileSession {
    ptr: *mut c_void,
}

impl Drop for FileSession {
    fn drop(&mut self) {
        if !self.ptr.is_null() {
            unsafe { tinyasr_file_free(self.ptr) };
        }
    }
}

impl Drop for TinyAsr {
    fn drop(&mut self) {
        if !self.models.is_null() {
            unsafe { tinyasr_free(self.models) };
        }
    }
}

impl TinyAsr {
    fn load(base_dir: &Path, model_name: &str, threads: u32, use_para: bool) -> Result<Self, String> {
        let asr_path = base_dir.join(model_name);
        let vad_path = base_dir.join("silero_vad.onnx");
        let para_path = base_dir.join("tinypar.tpar");

        for p in [&asr_path, &vad_path] {
            if !p.is_file() {
                return Err(format!("Required file not found: {}", p.display()));
            }
        }

        let asr_c = path_to_cstring(&asr_path)?;
        let vad_c = path_to_cstring(&vad_path)?;
        let mut err = vec![0u8; 512];

        let models = unsafe {
            tinyasr_load_file(asr_c.as_ptr(), vad_c.as_ptr(), err.as_mut_ptr() as *mut c_char, err.len())
        };
        if models.is_null() {
            return Err(format!("Model load error: {}", read_c_err(&err)));
        }

        let handle = Self { models };

        if use_para && para_path.is_file() {
            let para_c = path_to_cstring(&para_path)?;
            err.fill(0);
            let rc = unsafe {
                tinyasr_set_para_file(
                    handle.models,
                    para_c.as_ptr(),
                    err.as_mut_ptr() as *mut c_char,
                    err.len(),
                )
            };
            if rc != 1 {
                eprintln!("  [!] Warning: paragraph model skipped ({})", read_c_err(&err));
            }
        }

        if threads > 1 {
            unsafe { tinyasr_set_threads(handle.models, threads) };
        }

        Ok(handle)
    }

    fn drain(session: &FileSession, chunks: &mut Vec<Vec<Word>>) {
        loop {
            let ptr = unsafe { tinyasr_file_next(session.ptr) };
            if ptr.is_null() {
                break;
            }
            let s = unsafe { CStr::from_ptr(ptr) }.to_string_lossy();
            let mut parser = JsonParser::new(&s);
            let words = parser.parse_words();
            if !words.is_empty() {
                chunks.push(words);
            }
        }
    }

    fn new_session(&self, lang: &str, beam: u32) -> Result<FileSession, String> {
        let lang_c = CString::new(lang).map_err(|_| "Invalid language code".to_string())?;
        let mut err = vec![0u8; 512];
        let ptr = unsafe {
            tinyasr_file_new(
                self.models,
                lang_c.as_ptr(),
                beam,
                err.as_mut_ptr() as *mut c_char,
                err.len(),
            )
        };
        if ptr.is_null() {
            return Err(format!("Session error: {}", read_c_err(&err)));
        }
        Ok(FileSession { ptr })
    }

    fn transcribe_media(
        &self,
        ffmpeg_bin: &Path,
        media_file: &Path,
        lang: &str,
        beam: u32,
        ts_mode: TimestampMode,
        duration: Option<f64>,
    ) -> Result<String, String> {
        let session = self.new_session(lang, beam)?;

        let mut child = Command::new(ffmpeg_bin)
            .args(["-nostdin", "-i"])
            .arg(media_file)
            .args([
                "-map", "0:a:0",
                "-vn",
                "-ar", "16000",
                "-ac", "1",
                "-f", "f32le",
                "-loglevel", "error",
                "pipe:1",
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("Failed to start ffmpeg: {e}"))?;

        let mut stdout = child.stdout.take().ok_or("Failed to capture ffmpeg stdout")?;
        let mut stderr = child.stderr.take().ok_or("Failed to capture ffmpeg stderr")?;
        let stderr_thread = thread::spawn(move || {
            let mut s = String::new();
            let _ = stderr.read_to_string(&mut s);
            s
        });

        let mut chunks: Vec<Vec<Word>> = Vec::new();
        let mut total_samples: u64 = 0;
        let start_t = Instant::now();
        let mut last_ui = Instant::now();
        let mut last_len: usize = 0;

        let mut raw_buf = vec![0u8; 32000 * 4]; // 2 seconds of 16 kHz mono float32
        let mut leftover = [0u8; 4];
        let mut leftover_len: usize = 0;
        let mut samples: Vec<f32> = Vec::with_capacity(32004);
        let mut read_err: Option<String> = None;

        loop {
            match stdout.read(&mut raw_buf) {
                Ok(0) => break,
                Ok(n) => {
                    samples.clear();
                    let mut idx = 0;
                    if leftover_len > 0 {
                        let need = 4 - leftover_len;
                        if n >= need {
                            leftover[leftover_len..4].copy_from_slice(&raw_buf[..need]);
                            samples.push(f32::from_le_bytes(leftover));
                            leftover_len = 0;
                            idx = need;
                        } else {
                            leftover[leftover_len..leftover_len + n].copy_from_slice(&raw_buf[..n]);
                            leftover_len += n;
                            continue;
                        }
                    }

                    let rem = n - idx;
                    let full = (rem / 4) * 4;
                    for chunk in raw_buf[idx..idx + full].chunks_exact(4) {
                        samples.push(f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]));
                    }
                    let tail = rem - full;
                    if tail > 0 {
                        leftover[..tail].copy_from_slice(&raw_buf[idx + full..n]);
                        leftover_len = tail;
                    }

                    if !samples.is_empty() {
                        total_samples += samples.len() as u64;
                        unsafe { tinyasr_file_push(session.ptr, samples.as_ptr(), samples.len()) };
                        Self::drain(&session, &mut chunks);

                        if last_ui.elapsed().as_millis() >= 150 {
                            last_len = render_progress(
                                total_samples as f64 / 16000.0,
                                duration,
                                start_t,
                                last_len,
                                false,
                            );
                            last_ui = Instant::now();
                        }
                    }
                }
                Err(e) => {
                    read_err = Some(format!("Read error from ffmpeg: {e}"));
                    let _ = child.kill();
                    break;
                }
            }
        }

        let status = child.wait().map_err(|e| format!("Failed waiting on ffmpeg: {e}"))?;
        let stderr_msg = stderr_thread.join().unwrap_or_default();

        if let Some(err) = read_err {
            if last_len > 0 {
                println!();
            }
            return Err(err);
        }

        if !status.success() || total_samples == 0 {
            if last_len > 0 {
                println!();
            }
            let msg = stderr_msg.trim();
            return Err(if msg.is_empty() {
                "FFmpeg failed (or no audio stream)".to_string()
            } else {
                format!("FFmpeg failed: {msg}")
            });
        }

        last_len = render_progress(
            total_samples as f64 / 16000.0,
            duration,
            start_t,
            last_len,
            true,
        );
        unsafe { tinyasr_file_finish(session.ptr) };
        Self::drain(&session, &mut chunks);

        if last_len > 0 {
            println!();
        }

        Ok(format_transcript(&chunks, ts_mode))
    }
}

// ==========================================
//             PROGRESS & HELPERS
// ==========================================

fn render_progress(
    audio_sec: f64,
    duration: Option<f64>,
    start_t: Instant,
    last_len: usize,
    finalizing: bool,
) -> usize {
    let elapsed = start_t.elapsed().as_secs_f64().max(0.001);
    let speed = audio_sec / elapsed;

    let line = if let Some(dur) = duration.filter(|&d| d > 0.0) {
        let pct = if finalizing {
            100.0
        } else {
            ((audio_sec / dur) * 100.0).min(99.9)
        };
        let filled = ((20.0 * pct / 100.0) as usize).min(20);
        let bar = format!("{}{}", "#".repeat(filled), "-".repeat(20 - filled));
        let tail = if finalizing {
            format!("{speed:5.1}x | Finalizing...")
        } else {
            let eta = if speed > 0.0 {
                ((dur - audio_sec) / speed).max(0.0)
            } else {
                0.0
            };
            format!("{speed:5.1}x | ETA {}", format_time(eta))
        };
        format!(
            "  -> [{bar}] {pct:5.1}% | {} / {} | {tail}",
            format_time(audio_sec),
            format_time(dur)
        )
    } else {
        let tail = if finalizing {
            "Finalizing...".to_string()
        } else {
            format!("{speed:5.1}x")
        };
        format!("  -> Processed: {} | {tail}", format_time(audio_sec))
    };

    let pad = last_len.saturating_sub(line.len());
    print!("\r{line}{}", " ".repeat(pad));
    let _ = io::stdout().flush();
    line.len()
}

fn resolve_executable(cmd: &str) -> Option<PathBuf> {
    let direct = PathBuf::from(cmd);
    if direct.is_file() {
        return Some(direct);
    }
    let path_var = env::var_os("PATH")?;
    for dir in env::split_paths(&path_var) {
        let cand = dir.join(cmd);
        if cand.is_file() {
            return Some(cand);
        }
        #[cfg(windows)]
        {
            let cand_exe = dir.join(format!("{cmd}.exe"));
            if cand_exe.is_file() {
                return Some(cand_exe);
            }
        }
    }
    None
}

fn resolve_ffprobe(ffmpeg_bin: &Path) -> Option<PathBuf> {
    for name in ["ffprobe.exe", "ffprobe"] {
        let sib = ffmpeg_bin.with_file_name(name);
        if sib.is_file() {
            return Some(sib);
        }
    }
    resolve_executable("ffprobe")
}

fn get_media_duration(ffprobe_bin: Option<&Path>, media_file: &Path) -> Option<f64> {
    let bin = ffprobe_bin?;
    let out = Command::new(bin)
        .args([
            "-v", "error",
            "-show_entries", "format=duration",
            "-of", "default=noprint_wrappers=1:nokey=1",
        ])
        .arg(media_file)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let val: f64 = String::from_utf8_lossy(&out.stdout).trim().parse().ok()?;
    if val > 0.0 && val.is_finite() { Some(val) } else { None }
}

#[derive(Eq, PartialEq, Ord, PartialOrd)]
enum NatPart {
    Num(u128),
    Text(String),
}

fn natural_sort_key(path: &Path) -> Vec<NatPart> {
    let name = path.file_name().unwrap_or_default().to_string_lossy().to_lowercase();
    let mut parts = Vec::new();
    let mut chars = name.chars().peekable();
    while let Some(&c) = chars.peek() {
        if c.is_ascii_digit() {
            let mut num: u128 = 0;
            while let Some(&d) = chars.peek() {
                if let Some(v) = d.to_digit(10) {
                    num = num.saturating_mul(10).saturating_add(v as u128);
                    chars.next();
                } else {
                    break;
                }
            }
            parts.push(NatPart::Num(num));
        } else {
            let mut s = String::new();
            while let Some(&ch) = chars.peek() {
                if ch.is_ascii_digit() {
                    break;
                }
                s.push(ch);
                chars.next();
            }
            parts.push(NatPart::Text(s));
        }
    }
    parts
}

fn sanitize_filename(name: &str, fallback: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| match c {
            '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' => '_',
            _ => c,
        })
        .collect();
    let trimmed = cleaned.trim_end_matches([' ', '.']);
    if trimmed.is_empty() {
        fallback.to_string()
    } else {
        trimmed.to_string()
    }
}

fn get_unique_path(base_dir: &Path, stem: &str, suffix: &str) -> PathBuf {
    let mut cand = base_dir.join(format!("{stem}{suffix}"));
    let mut counter: u32 = 1;
    while cand.exists() {
        cand = base_dir.join(format!("{stem}_{counter}{suffix}"));
        counter += 1;
    }
    cand
}

fn normalize_dashes(s: &str) -> String {
    let chars: Vec<char> = s.chars().collect();
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '-' {
            while out.ends_with(char::is_whitespace) {
                out.pop();
            }
            out.push('-');
            i += 1;
            while i < chars.len() && chars[i].is_whitespace() {
                i += 1;
            }
        } else {
            out.push(chars[i]);
            i += 1;
        }
    }
    out
}

fn parse_selection(selection: &str, total: usize) -> Result<(Vec<usize>, bool), String> {
    let raw = selection.trim().to_ascii_lowercase();
    if raw.is_empty() || raw == "all" || raw == "a" {
        return Ok(((0..total).collect(), true));
    }

    let mut indices = Vec::new();
    let mut seen = HashSet::new();
    let normalized = normalize_dashes(&raw);

    for token in normalized
        .split(|c: char| c.is_whitespace() || c == ',')
        .filter(|t| !t.is_empty())
    {
        if let Some((a, b)) = token.split_once('-') {
            if b.contains('-') {
                return Err(format!("Invalid range: '{token}'"));
            }
            let start: usize = a.parse().map_err(|_| format!("Invalid range: '{token}'"))?;
            let end: usize = b.parse().map_err(|_| format!("Invalid range: '{token}'"))?;
            if start < 1 || start > total || end < 1 || end > total {
                return Err(format!("Range '{token}' is out of bounds (1-{total})."));
            }
            if start <= end {
                for n in start..=end {
                    let idx = n - 1;
                    if seen.insert(idx) {
                        indices.push(idx);
                    }
                }
            } else {
                for n in (end..=start).rev() {
                    let idx = n - 1;
                    if seen.insert(idx) {
                        indices.push(idx);
                    }
                }
            }
        } else {
            let num: usize = token.parse().map_err(|_| format!("Invalid entry: '{token}'"))?;
            if num < 1 || num > total {
                return Err(format!("Number '{num}' is out of bounds (1-{total})."));
            }
            let idx = num - 1;
            if seen.insert(idx) {
                indices.push(idx);
            }
        }
    }

    Ok((indices, false))
}

fn parse_bool_val(v: &str) -> Option<bool> {
    match v.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    }
}

fn load_optional_ini(cfg: &mut Config) {
    let Some(exe_dir) = env::current_exe().ok().and_then(|p| p.parent().map(Path::to_path_buf)) else {
        return;
    };
    let ini_path = exe_dir.join("tinyasr-batch.ini");
    let Ok(text) = fs::read_to_string(&ini_path) else {
        return;
    };
    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') || line.starts_with('[') {
            continue;
        }
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let key = k.trim().to_ascii_lowercase();
        let val = v.trim().trim_matches('"');
        match key.as_str() {
            "models_dir" if !val.is_empty() => cfg.models_dir = Some(PathBuf::from(val)),
            "ffmpeg" if !val.is_empty() => cfg.ffmpeg = val.to_string(),
            "language" | "lang" if !val.is_empty() => cfg.language = val.to_string(),
            "threads" => {
                if let Ok(n) = val.parse::<u32>() {
                    cfg.threads = n.max(1);
                }
            }
            "beam" => {
                if let Ok(n) = val.parse::<u32>() {
                    cfg.beam = n;
                }
            }
            "paragraphs" | "use_paragraphs" => {
                if let Some(b) = parse_bool_val(val) {
                    cfg.paragraphs = b;
                }
            }
            "timestamps" | "ts" => {
                if let Some(mode) = TimestampMode::parse(val) {
                    cfg.timestamps = mode;
                }
            }
            "skip_existing" => {
                if let Some(b) = parse_bool_val(val) {
                    cfg.skip_existing = b;
                }
            }
            "merge" | "merge_output" => match val.to_ascii_lowercase().as_str() {
                "auto" => cfg.merge = MergeMode::Auto,
                "true" | "1" | "yes" | "always" => cfg.merge = MergeMode::Always,
                "false" | "0" | "no" | "separate" => cfg.merge = MergeMode::Separate,
                _ => {}
            },
            _ => {}
        }
    }
}

fn print_help() {
    println!("tinyasr-batch - Native Windows Batch Media Transcriber (TinyASR)");
    println!();
    println!("Usage: tinyasr-batch [OPTIONS]");
    println!("  -l, --lang <CODE>     Language: hi (Hinglish, default), hi-Deva, en");
    println!("  -t, --threads <N>     CPU threads (default: 6)");
    println!("  -b, --beam <N>        Beam width: 0=default(4), 1=greedy fastest");
    println!("      --ts <MODE>       Timestamps: para (default), seg, srt, none");
    println!("      --srt             Shortcut for --ts srt (saves <filename>.srt)");
    println!("      --no-ts           Shortcut for --ts none (plain text)");
    println!("  -m, --models <DIR>    Folder containing .tzf, silero_vad.onnx, tinypar.tpar");
    println!("      --ffmpeg <PATH>   Path to ffmpeg executable (default: ffmpeg)");
    println!("      --merge           Always merge output into <folder_name>.txt");
    println!("      --separate        Always save individual <filename>.txt files");
    println!("      --no-skip         Do not skip existing transcripts (auto-number instead)");
    println!("      --no-para         Disable tinypar paragraph splitting");
    println!("      --self-test       Verify models load, JSON timestamps, and 1s silence test");
    println!("  -h, --help            Show this help message");
}

fn parse_args(cfg: &mut Config) -> Result<bool, String> {
    let mut args = env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-h" | "--help" => {
                print_help();
                return Ok(true);
            }
            "-l" | "--lang" => {
                cfg.language = args.next().ok_or("Missing value for --lang")?;
            }
            "-t" | "--threads" => {
                let v = args.next().ok_or("Missing value for --threads")?;
                cfg.threads = v.parse::<u32>().map_err(|_| "Invalid --threads value")?.max(1);
            }
            "-b" | "--beam" => {
                let v = args.next().ok_or("Missing value for --beam")?;
                cfg.beam = v.parse::<u32>().map_err(|_| "Invalid --beam value")?;
            }
            "--ts" | "--timestamps" => {
                let v = args.next().ok_or("Missing value for --ts (use para, seg, srt, none)")?;
                cfg.timestamps = TimestampMode::parse(&v)
                    .ok_or_else(|| format!("Invalid --ts mode '{v}' (use: para, seg, srt, none)"))?;
            }
            "--srt" => cfg.timestamps = TimestampMode::Srt,
            "--no-ts" => cfg.timestamps = TimestampMode::None,
            "-m" | "--models" => {
                let v = args.next().ok_or("Missing value for --models")?;
                cfg.models_dir = Some(PathBuf::from(v));
            }
            "--ffmpeg" => {
                cfg.ffmpeg = args.next().ok_or("Missing value for --ffmpeg")?;
            }
            "--merge" => cfg.merge = MergeMode::Always,
            "--separate" => cfg.merge = MergeMode::Separate,
            "--no-skip" => cfg.skip_existing = false,
            "--no-para" => cfg.paragraphs = false,
            "--self-test" => cfg.self_test = true,
            other => return Err(format!("Unknown option: {other} (use --help)")),
        }
    }
    Ok(false)
}

fn resolve_models_dir(explicit: Option<&Path>) -> Result<PathBuf, String> {
    if let Some(dir) = explicit {
        return Ok(dir.to_path_buf());
    }
    if let Ok(exe) = env::current_exe()
        && let Some(dir) = exe.parent()
        && dir.join("silero_vad.onnx").is_file()
    {
        return Ok(dir.to_path_buf());
    }
    let fallback = PathBuf::from(DEFAULT_FALLBACK_DIR);
    if fallback.join("silero_vad.onnx").is_file() {
        return Ok(fallback);
    }
    Err(format!(
        "Models not found next to tinyasr-batch.exe or in {DEFAULT_FALLBACK_DIR}. Pass --models <dir>."
    ))
}

fn run_self_test(models_dir: &Path, cfg: &Config) -> Result<(), String> {
    let ver = unsafe { tinyasr_version() };
    println!("tinyasr_version = {ver}");
    if ver < 10 {
        return Err(format!("Unexpected tinyasr_version: {ver}"));
    }

    // Verify timestamp parser & formatters
    let sample = r#"[{"text":"Hello","start":1.25,"end":1.8},{"text":"world.","start":1.9,"end":2.4},{"text":"\n\n","start":2.4,"end":2.4,"join":true},{"text":"Next.","start":65.0,"end":66.5}]"#;
    let parsed = vec![JsonParser::new(sample).parse_words()];
    let para = format_transcript(&parsed, TimestampMode::Para);
    let seg = format_transcript(&parsed, TimestampMode::Seg);
    let srt = format_transcript(&parsed, TimestampMode::Srt);
    if !para.contains("[00:01] Hello world.\n\n[01:05] Next.") {
        return Err(format!("Unexpected para format: {para:?}"));
    }
    if !seg.contains("[00:01 - 00:02] Hello world.") || !seg.contains("[01:05 - 01:06] Next.") {
        return Err(format!("Unexpected seg format: {seg:?}"));
    }
    if !srt.contains("00:00:01,250 --> 00:00:02,400") || !srt.contains("00:01:05,000 --> 00:01:06,500") {
        return Err(format!("Unexpected srt format: {srt:?}"));
    }

    let model_name = model_for_lang(&cfg.language)
        .ok_or_else(|| format!("Unsupported language: {}", cfg.language))?;
    let asr = TinyAsr::load(models_dir, model_name, cfg.threads, cfg.paragraphs)?;
    let session = asr.new_session(&cfg.language, cfg.beam)?;
    let silence = vec![0.0f32; 16000];
    unsafe {
        tinyasr_file_push(session.ptr, silence.as_ptr(), silence.len());
        tinyasr_file_finish(session.ptr);
    }
    let mut chunks = Vec::new();
    TinyAsr::drain(&session, &mut chunks);
    println!("SELF-TEST PASSED!");
    Ok(())
}

// ==========================================
//                 MAIN
// ==========================================

fn main() {
    let mut cfg = Config::default();
    load_optional_ini(&mut cfg);

    match parse_args(&mut cfg) {
        Ok(true) => return,
        Ok(false) => {}
        Err(e) => {
            eprintln!("[-] ERROR: {e}");
            std::process::exit(1);
        }
    }

    let models_dir = match resolve_models_dir(cfg.models_dir.as_deref()) {
        Ok(d) => d,
        Err(e) => {
            eprintln!("[-] ERROR: {e}");
            std::process::exit(1);
        }
    };

    if cfg.self_test {
        if let Err(e) = run_self_test(&models_dir, &cfg) {
            eprintln!("[-] SELF-TEST FAILED: {e}");
            std::process::exit(1);
        }
        return;
    }

    let Some(ffmpeg_bin) = resolve_executable(&cfg.ffmpeg) else {
        eprintln!("[-] ERROR: FFmpeg executable not found: {}", cfg.ffmpeg);
        std::process::exit(1);
    };
    let ffprobe_bin = resolve_ffprobe(&ffmpeg_bin);

    let Some(model_name) = model_for_lang(&cfg.language) else {
        eprintln!("[-] ERROR: Unsupported language '{}'. Use: hi, hi-Deva, en", cfg.language);
        std::process::exit(1);
    };

    let base_dir = match env::current_dir() {
        Ok(d) => d,
        Err(e) => {
            eprintln!("[-] ERROR: Cannot read current directory: {e}");
            std::process::exit(1);
        }
    };

    let mut media_files: Vec<PathBuf> = fs::read_dir(&base_dir)
        .into_iter()
        .flatten()
        .filter_map(|entry| entry.ok().map(|e| e.path()))
        .filter(|p| {
            p.is_file()
                && p.extension()
                    .and_then(|e| e.to_str())
                    .map(|ext| MEDIA_EXTS.contains(&ext.to_ascii_lowercase().as_str()))
                    .unwrap_or(false)
        })
        .collect();

    media_files.sort_by_key(|p| natural_sort_key(p));

    if media_files.is_empty() {
        println!("\n[-] No supported video or audio files found in this directory.");
        return;
    }

    let out_ext = if cfg.timestamps == TimestampMode::Srt { ".srt" } else { ".txt" };

    println!("\n[ Batch Media Transcriber - TinyASR Native ]");
    println!("\n--- Detected Files ---");
    for (i, f) in media_files.iter().enumerate() {
        let name = f.file_name().unwrap_or_default().to_string_lossy();
        println!("  {}. {name}", i + 1);
    }

    println!("\nSelection Options:");
    if cfg.timestamps == TimestampMode::Srt {
        println!("  [Enter / all] Transcribe ALL files -> separate <filename>.srt");
    } else {
        println!("  [Enter / all] Transcribe ALL files -> <folder_name>.txt");
    }
    println!("  [3]           Single file -> <filename>{out_ext}");
    println!("  [1 2 / 2-5]   Specific files or range -> separate <filename>{out_ext}");

    print!("\nChoice: ");
    let _ = io::stdout().flush();
    let mut selection = String::new();
    if io::stdin().read_line(&mut selection).is_err() {
        println!("\n[!] Cancelled.");
        return;
    }

    let (indices, selected_all) = match parse_selection(&selection, media_files.len()) {
        Ok(v) => v,
        Err(e) => {
            println!("\n[-] {e}");
            return;
        }
    };

    if indices.is_empty() {
        println!("\n[-] No files selected.");
        return;
    }

    let selected_files: Vec<&PathBuf> = indices.iter().map(|&i| &media_files[i]).collect();

    let use_merge = if cfg.timestamps == TimestampMode::Srt {
        false
    } else {
        match cfg.merge {
            MergeMode::Auto => selected_all && selected_files.len() > 1,
            MergeMode::Always => true,
            MergeMode::Separate => false,
        }
    };

    let folder_name = base_dir
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "transcript".to_string());
    let merged_stem = sanitize_filename(&folder_name, "transcript");
    let merged_path = if use_merge {
        Some(get_unique_path(&base_dir, &merged_stem, out_ext))
    } else {
        None
    };

    println!(
        "\n[+] Loading TinyASR ({model_name}, lang='{}', threads={}, ts={})...",
        cfg.language,
        cfg.threads,
        cfg.timestamps.as_str()
    );
    let asr = match TinyAsr::load(&models_dir, model_name, cfg.threads, cfg.paragraphs) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("[-] ERROR: {e}");
            std::process::exit(1);
        }
    };

    println!("[+] Queued {} file(s).", selected_files.len());
    if let Some(mp) = &merged_path {
        println!(
            "[+] Merged output will stream to: {}",
            mp.file_name().unwrap_or_default().to_string_lossy()
        );
    } else {
        println!("[+] Output mode: individual <filename>{out_ext} per file");
    }

    let mut merged_started = false;
    let mut used_stems: HashSet<String> = HashSet::new();
    let mut succeeded: Vec<String> = Vec::new();
    let mut skipped: Vec<String> = Vec::new();
    let mut failed: Vec<String> = Vec::new();

    for (idx, media) in selected_files.iter().enumerate() {
        let media_name = media.file_name().unwrap_or_default().to_string_lossy().into_owned();
        println!("\n==========================================");
        println!("[{}/{}] Processing: {media_name}", idx + 1, selected_files.len());
        println!("==========================================");

        let mut out_file: Option<PathBuf> = None;
        if !use_merge {
            let raw_stem = media.file_stem().unwrap_or_default().to_string_lossy();
            let base_stem = sanitize_filename(&raw_stem, "unnamed");
            let ext = media
                .extension()
                .unwrap_or_default()
                .to_string_lossy()
                .to_ascii_lowercase();

            let mut stem = base_stem.clone();
            if used_stems.contains(&stem.to_ascii_lowercase()) {
                stem = format!("{base_stem}_{ext}");
            }
            let mut suffix_num = 2u32;
            while used_stems.contains(&stem.to_ascii_lowercase()) {
                stem = format!("{base_stem}_{ext}_{suffix_num}");
                suffix_num += 1;
            }
            used_stems.insert(stem.to_ascii_lowercase());

            let candidate = base_dir.join(format!("{stem}{out_ext}"));
            let exists_non_empty = candidate.is_file()
                && candidate.metadata().map(|m| m.len() > 0).unwrap_or(false);
            if cfg.skip_existing && exists_non_empty {
                println!(
                    "  -> [~] Skipped (already exists): {}",
                    candidate.file_name().unwrap_or_default().to_string_lossy()
                );
                skipped.push(media_name);
                continue;
            }
            out_file = Some(if cfg.skip_existing {
                candidate
            } else {
                get_unique_path(&base_dir, &stem, out_ext)
            });
        }

        let duration = get_media_duration(ffprobe_bin.as_deref(), media);
        let t0 = Instant::now();
        match asr.transcribe_media(
            &ffmpeg_bin,
            media,
            &cfg.language,
            cfg.beam,
            cfg.timestamps,
            duration,
        ) {
            Ok(text) if text.is_empty() => {
                println!("  -> [-] No speech detected (empty transcript) for '{media_name}'. Skipping.");
                failed.push(media_name);
            }
            Ok(text) => {
                let elapsed = t0.elapsed().as_secs_f64();
                if let Some(mp) = &merged_path {
                    let write_res = OpenOptions::new()
                        .create(true)
                        .append(true)
                        .open(mp)
                        .and_then(|mut mf| {
                            if merged_started {
                                mf.write_all(b"\n\n")?;
                            }
                            write!(mf, "=== {media_name} ===\n{text}\n")?;
                            mf.flush()
                        });
                    match write_res {
                        Ok(()) => {
                            merged_started = true;
                            println!(
                                "  -> [V] Appended to: {} ({elapsed:.1}s)",
                                mp.file_name().unwrap_or_default().to_string_lossy()
                            );
                            succeeded.push(media_name);
                        }
                        Err(e) => {
                            println!("  -> [-] Write error: {e}");
                            failed.push(media_name);
                        }
                    }
                } else if let Some(of) = &out_file {
                    match fs::write(of, format!("{text}\n")) {
                        Ok(()) => {
                            println!(
                                "  -> [V] Saved: {} ({elapsed:.1}s)",
                                of.file_name().unwrap_or_default().to_string_lossy()
                            );
                            succeeded.push(media_name);
                        }
                        Err(e) => {
                            println!("  -> [-] Write error: {e}");
                            failed.push(media_name);
                        }
                    }
                }
            }
            Err(e) => {
                println!("  -> [-] Failed for '{media_name}': {e}");
                failed.push(media_name);
            }
        }
    }

    println!("\n==========================================");
    println!(
        "[V] Finished | Succeeded: {} | Skipped: {} | Failed: {}",
        succeeded.len(),
        skipped.len(),
        failed.len()
    );
    if let Some(mp) = &merged_path
        && merged_started
    {
        println!(
            "    Merged file: {}",
            mp.file_name().unwrap_or_default().to_string_lossy()
        );
    }
    if !failed.is_empty() {
        println!("    Failed files:");
        for name in &failed {
            println!("      - {name}");
        }
    }
    println!("==========================================");
}
