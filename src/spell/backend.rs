use std::collections::HashSet;
use std::env;
use std::fs;
use std::fs::OpenOptions;
use std::io;
use std::io::Read;
use std::io::Seek;
use std::io::SeekFrom;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use encoding_rs::Encoding;
use harper_core::spell::Dictionary as HarperDictionary;
use harper_core::spell::FstDictionary;
use harper_core::spell::suggest_correct_spelling_str;
use unicode_normalization::UnicodeNormalization;

/// Configuration used to construct a [`SpellChecker`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SpellConfig {
    pub enabled: bool,
    pub lang: Option<String>,
    pub personal_dict_path: Option<PathBuf>,
}

impl Default for SpellConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            lang: None,
            personal_dict_path: default_personal_dict_path(),
        }
    }
}

/// Identifies which dictionary backend is currently loaded.
#[cfg(test)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DictionarySource {
    Unloaded,
    Hunspell(String),
    EmbeddedEnglish,
    TestWordList,
}

enum Backend {
    Unloaded,
    Hunspell {
        dict: Box<spellbook::Dictionary>,
        lang: String,
    },
    Embedded(Arc<FstDictionary>),
    #[cfg(test)]
    TestWordList(HashSet<String>),
}

/// Manages dictionary lookup, spelling suggestions, personal dictionary
/// persistence, and session-ignored words.
pub struct SpellChecker {
    enabled: bool,
    requested_lang: Option<String>,
    personal_dict_path: Option<PathBuf>,
    backend: Backend,
    personal_words: HashSet<String>,
    session_ignored: HashSet<String>,
    personal_loaded: bool,
}

impl Default for SpellChecker {
    fn default() -> Self {
        Self::lazy(SpellConfig::default())
    }
}

impl SpellChecker {
    /// Creates a spellchecker that defers loading its dictionary until first
    /// use (or until [`Self::ensure_loaded`] is called).
    pub fn lazy(config: SpellConfig) -> Self {
        Self {
            enabled: config.enabled,
            requested_lang: config.lang,
            personal_dict_path: config.personal_dict_path,
            backend: Backend::Unloaded,
            personal_words: HashSet::new(),
            session_ignored: HashSet::new(),
            personal_loaded: false,
        }
    }

    /// Creates a spellchecker and validates any explicitly requested language
    /// up front so CLI errors surface immediately on startup.
    pub fn from_config(config: SpellConfig) -> io::Result<Self> {
        let mut checker = Self::lazy(config);
        if checker.requested_lang.is_some() && checker.enabled {
            checker.ensure_loaded()?;
        }
        Ok(checker)
    }

    /// Creates a lightweight in-memory spellchecker for deterministic unit
    /// tests without loading the full curated dictionary.
    #[cfg(test)]
    pub fn with_test_words<I, S>(
        words: I,
        personal_dict_path: Option<PathBuf>,
    ) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let word_set: HashSet<String> = words.into_iter().map(Into::into).collect();
        let personal_words = personal_dict_path
            .as_deref()
            .map(load_personal_words)
            .unwrap_or_default();
        Self {
            enabled: true,
            requested_lang: None,
            personal_dict_path,
            backend: Backend::TestWordList(word_set),
            personal_words,
            session_ignored: HashSet::new(),
            personal_loaded: true,
        }
    }

    /// Creates a spellchecker backed by raw Hunspell `.aff` and `.dic` data.
    #[cfg(test)]
    pub fn from_hunspell_str(
        aff: &str,
        dic: &str,
        lang: impl Into<String>,
        personal_dict_path: Option<PathBuf>,
    ) -> io::Result<Self> {
        let mut dict = spellbook::Dictionary::new(aff, dic)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("{e:?}")))?;
        let personal_words = personal_dict_path
            .as_deref()
            .map(load_personal_words)
            .unwrap_or_default();
        for word in &personal_words {
            add_hunspell_word(&mut dict, word);
        }
        Ok(Self {
            enabled: true,
            requested_lang: None,
            personal_dict_path,
            backend: Backend::Hunspell {
                dict: Box::new(dict),
                lang: lang.into(),
            },
            personal_words,
            session_ignored: HashSet::new(),
            personal_loaded: true,
        })
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    pub fn requested_lang(&self) -> Option<&str> {
        self.requested_lang.as_deref()
    }

    /// Toggles spellchecking on or off and returns the new enabled state.
    pub fn toggle(&mut self) -> io::Result<bool> {
        if self.enabled {
            self.enabled = false;
            return Ok(false);
        }
        self.ensure_loaded()?;
        self.enabled = true;
        Ok(true)
    }

    /// Updates the session spellcheck language (`None` uses automatic locale
    /// detection with built-in English fallback). On error, keeps the existing
    /// language and dictionary backend unchanged.
    pub fn set_lang(
        &mut self,
        lang: Option<String>,
    ) -> io::Result<()> {
        let search_dirs = hunspell_search_dirs();
        self.set_lang_in_dirs(lang, &search_dirs)
    }

    fn set_lang_in_dirs(
        &mut self,
        lang: Option<String>,
        search_dirs: &[PathBuf],
    ) -> io::Result<()> {
        let normalized = lang
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty());
        self.ensure_personal_loaded();
        if normalized.is_some() || self.enabled {
            let next_backend =
                load_backend(normalized.as_deref(), search_dirs, &self.personal_words)?;
            self.backend = next_backend;
        } else {
            self.backend = Backend::Unloaded;
        }
        self.requested_lang = normalized;
        Ok(())
    }

    fn ensure_personal_loaded(&mut self) {
        if !self.personal_loaded {
            if let Some(path) = self.personal_dict_path.as_deref() {
                self.personal_words = load_personal_words(path);
            }
            self.personal_loaded = true;
        }
    }

    #[cfg(test)]
    pub fn source(&self) -> DictionarySource {
        match &self.backend {
            Backend::Unloaded => DictionarySource::Unloaded,
            Backend::Hunspell { lang, .. } => DictionarySource::Hunspell(lang.clone()),
            Backend::Embedded(_) => DictionarySource::EmbeddedEnglish,
            Backend::TestWordList(_) => DictionarySource::TestWordList,
        }
    }

    pub fn source_label(&self) -> String {
        match &self.backend {
            Backend::Unloaded => "unloaded".into(),
            Backend::Hunspell { lang, .. } => format!("Hunspell {lang}"),
            Backend::Embedded(_) => "built-in English".into(),
            #[cfg(test)]
            Backend::TestWordList(_) => "test dictionary".into(),
        }
    }

    /// Ensures the dictionary backend and personal dictionary file are loaded.
    pub fn ensure_loaded(&mut self) -> io::Result<()> {
        self.ensure_personal_loaded();
        if !matches!(self.backend, Backend::Unloaded) {
            return Ok(());
        }
        let search_dirs = hunspell_search_dirs();
        self.backend = load_backend(
            self.requested_lang.as_deref(),
            &search_dirs,
            &self.personal_words,
        )?;
        Ok(())
    }

    /// Checks whether a word is spelled correctly.
    pub fn check(
        &mut self,
        word: &str,
    ) -> bool {
        if !self.enabled || word.is_empty() {
            return true;
        }
        if self.ensure_loaded().is_err() {
            return true;
        }
        let normalized = normalize_word(word);
        let candidate = normalized.as_str();
        if matches_word_set(&self.session_ignored, candidate)
            || matches_word_set(&self.personal_words, candidate)
        {
            return true;
        }
        if check_backend(&self.backend, candidate) {
            return true;
        }
        // Accept English possessive forms such as "editor's" when the base word
        // is valid in any active dictionary or custom list.
        if let Some(stem) = strip_possessive(candidate)
            && (matches_word_set(&self.session_ignored, stem)
                || matches_word_set(&self.personal_words, stem)
                || check_backend(&self.backend, stem))
        {
            return true;
        }
        false
    }

    /// Returns up to `limit` spelling suggestions for `word`.
    pub fn suggest(
        &mut self,
        word: &str,
        limit: usize,
    ) -> Vec<String> {
        if limit == 0 || word.is_empty() {
            return Vec::new();
        }
        if self.ensure_loaded().is_err() {
            return Vec::new();
        }
        let normalized = normalize_word(word);
        let query = normalized.as_str();
        let mut raw = Vec::new();
        match &self.backend {
            Backend::Unloaded => {}
            Backend::Hunspell { dict, .. } => {
                dict.suggest(query, &mut raw);
            }
            Backend::Embedded(fst) => {
                raw = suggest_correct_spelling_str(query, 64, 2, fst.as_ref());
                if raw.is_empty() && query.chars().count() >= 4 {
                    raw = suggest_correct_spelling_str(query, 32, 3, fst.as_ref());
                }
                append_wordlist_suggestions(query, &self.personal_words, &mut raw);
            }
            #[cfg(test)]
            Backend::TestWordList(words) => {
                append_wordlist_suggestions(query, words, &mut raw);
                append_wordlist_suggestions(query, &self.personal_words, &mut raw);
            }
        }
        let mut out = Vec::with_capacity(limit.min(raw.len()));
        let mut seen = HashSet::new();
        for item in raw {
            let formatted = preserve_case(query, &item);
            if formatted == word || formatted == query {
                continue;
            }
            if seen.insert(formatted.clone()) {
                out.push(formatted);
                if out.len() == limit {
                    break;
                }
            }
        }
        out
    }

    /// Adds a word to the persistent personal dictionary and active session.
    pub fn add_to_dictionary(
        &mut self,
        word: &str,
    ) -> io::Result<()> {
        let cleaned = normalize_word(word.trim());
        if cleaned.is_empty() {
            return Ok(());
        }
        let _ = self.ensure_loaded();
        let inserted = self.personal_words.insert(cleaned.clone());
        if let Backend::Hunspell { dict, .. } = &mut self.backend {
            add_hunspell_word(dict, &cleaned);
        }
        if inserted && let Some(path) = self.personal_dict_path.as_deref() {
            append_personal_word(path, &cleaned)?;
        }
        Ok(())
    }

    /// Ignores a word for the remainder of the current editor session.
    pub fn ignore_in_session(
        &mut self,
        word: &str,
    ) {
        let cleaned = normalize_word(word.trim());
        if cleaned.is_empty() {
            return;
        }
        self.session_ignored.insert(cleaned);
    }
}

fn check_backend(
    backend: &Backend,
    word: &str,
) -> bool {
    match backend {
        Backend::Unloaded => true,
        Backend::Hunspell { dict, .. } => dict.check(word),
        Backend::Embedded(fst) => fst.contains_word_str(word),
        #[cfg(test)]
        Backend::TestWordList(words) => matches_word_set(words, word),
    }
}

fn add_hunspell_word(
    dict: &mut spellbook::Dictionary,
    word: &str,
) {
    // Hunspell dictionary lines use '/' to attach affix flags, so only pass
    // slash-free words into spellbook; personal_words still covers all entries.
    if !word.contains('/') && !word.contains('\n') && !word.contains('\r') {
        let _ = dict.add(word);
    }
}

fn load_backend(
    requested_lang: Option<&str>,
    search_dirs: &[PathBuf],
    personal_words: &HashSet<String>,
) -> io::Result<Backend> {
    if let Some(lang) = requested_lang {
        let candidates = locale_candidates(lang);
        for candidate in &candidates {
            if let Some((aff_path, dic_path)) = find_hunspell_files(candidate, search_dirs) {
                let mut dict = load_hunspell_pair(&aff_path, &dic_path)?;
                for word in personal_words {
                    add_hunspell_word(&mut dict, word);
                }
                return Ok(Backend::Hunspell {
                    dict: Box::new(dict),
                    lang: candidate.clone(),
                });
            }
        }
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("Spellcheck dictionary not found for language '{lang}'"),
        ));
    }

    // Automatic mode: try a system Hunspell dictionary for the user's locale,
    // then fall back to the built-in English dictionary.
    for candidate in system_locale_candidates() {
        if let Some((aff_path, dic_path)) = find_hunspell_files(&candidate, search_dirs)
            && let Ok(mut dict) = load_hunspell_pair(&aff_path, &dic_path)
        {
            for word in personal_words {
                add_hunspell_word(&mut dict, word);
            }
            return Ok(Backend::Hunspell {
                dict: Box::new(dict),
                lang: candidate,
            });
        }
    }

    Ok(Backend::Embedded(FstDictionary::curated()))
}

fn load_hunspell_pair(
    aff_path: &Path,
    dic_path: &Path,
) -> io::Result<spellbook::Dictionary> {
    let aff_bytes = fs::read(aff_path)?;
    let dic_bytes = fs::read(dic_path)?;
    let encoding = detect_hunspell_encoding(&aff_bytes)?;
    let aff = decode_hunspell_bytes(&aff_bytes, encoding, aff_path)?;
    let dic = decode_hunspell_bytes(&dic_bytes, encoding, dic_path)?;
    spellbook::Dictionary::new(&aff, &dic).map_err(|e| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "Failed to parse Hunspell dictionary {}: {e:?}",
                dic_path.display()
            ),
        )
    })
}

fn detect_hunspell_encoding(aff_bytes: &[u8]) -> io::Result<&'static Encoding> {
    let bytes = aff_bytes
        .strip_prefix(&[0xEF, 0xBB, 0xBF])
        .unwrap_or(aff_bytes);
    for raw_line in bytes.split(|&b| b == b'\n') {
        let line = trim_ascii_bytes(raw_line);
        if line.is_empty() || line[0] == b'#' {
            continue;
        }
        let mut parts = line
            .split(|&b| b == b' ' || b == b'\t')
            .filter(|part| !part.is_empty());
        let Some(keyword) = parts.next() else {
            continue;
        };
        if keyword.eq_ignore_ascii_case(b"SET")
            && let Some(raw_label) = parts.next()
        {
            let label = std::str::from_utf8(raw_label).map_err(|_| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "Invalid non-UTF-8 encoding name in Hunspell SET directive",
                )
            })?;
            return resolve_hunspell_encoding(label);
        }
    }
    Ok(encoding_rs::UTF_8)
}

fn trim_ascii_bytes(mut bytes: &[u8]) -> &[u8] {
    while let Some(&first) = bytes.first()
        && first.is_ascii_whitespace()
    {
        bytes = &bytes[1..];
    }
    while let Some(&last) = bytes.last()
        && last.is_ascii_whitespace()
    {
        bytes = &bytes[..bytes.len() - 1];
    }
    bytes
}

fn resolve_hunspell_encoding(label: &str) -> io::Result<&'static Encoding> {
    let trimmed = label.trim();
    if trimmed.eq_ignore_ascii_case("UTF-8") || trimmed.eq_ignore_ascii_case("UTF8") {
        return Ok(encoding_rs::UTF_8);
    }
    if let Some(enc) = Encoding::for_label(trimmed.as_bytes()) {
        return Ok(enc);
    }
    let lower = trimmed.to_ascii_lowercase();
    if let Some(rest) = lower.strip_prefix("microsoft-cp")
        && let Some(enc) = Encoding::for_label(format!("windows-{rest}").as_bytes())
    {
        return Ok(enc);
    }
    if let Some(rest) = lower.strip_prefix("iso8859-")
        && let Some(enc) = Encoding::for_label(format!("iso-8859-{rest}").as_bytes())
    {
        return Ok(enc);
    }
    if lower == "tis620-2533" || lower == "tis-620" {
        return Ok(encoding_rs::WINDOWS_874);
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidData,
        format!("Unsupported Hunspell encoding '{trimmed}'"),
    ))
}

fn decode_hunspell_bytes(
    raw: &[u8],
    encoding: &'static Encoding,
    path: &Path,
) -> io::Result<String> {
    if encoding == encoding_rs::UTF_8 {
        let stripped = raw.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(raw);
        return std::str::from_utf8(stripped)
            .map(str::to_owned)
            .map_err(|e| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("{}: invalid UTF-8: {e}", path.display()),
                )
            });
    }
    let (decoded, had_errors) = encoding.decode_without_bom_handling(raw);
    if had_errors {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "{}: invalid {} byte sequence",
                path.display(),
                encoding.name()
            ),
        ));
    }
    Ok(decoded.into_owned())
}

pub(super) fn default_personal_dict_path() -> Option<PathBuf> {
    crate::config::app_config_dir().map(|dir| dir.join("dictionary.txt"))
}

fn hunspell_search_dirs() -> Vec<PathBuf> {
    hunspell_search_dirs_from(
        env::var_os("DICPATH").as_deref(),
        dirs::data_dir(),
        dirs::home_dir(),
    )
}

fn hunspell_search_dirs_from(
    dicpath: Option<&std::ffi::OsStr>,
    data_dir: Option<PathBuf>,
    home_dir: Option<PathBuf>,
) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(dicpath) = dicpath {
        dirs.extend(env::split_paths(dicpath).filter(|p| !p.as_os_str().is_empty()));
    }
    if let Some(data_dir) = data_dir {
        dirs.push(data_dir.join("hunspell"));
    }
    if let Some(home) = home_dir {
        dirs.push(home.join(".hunspell"));
        #[cfg(target_os = "macos")]
        dirs.push(home.join("Library").join("Spelling"));
    }
    dirs.push(PathBuf::from("/usr/share/hunspell"));
    dirs.push(PathBuf::from("/usr/share/myspell/dicts"));
    dirs.push(PathBuf::from("/usr/share/myspell"));
    dirs.push(PathBuf::from("/usr/local/share/hunspell"));
    #[cfg(target_os = "macos")]
    dirs.push(PathBuf::from("/Library/Spelling"));
    dirs
}

fn system_locale_candidates() -> Vec<String> {
    for var in ["LC_ALL", "LC_MESSAGES", "LANG"] {
        if let Ok(value) = env::var(var) {
            let trimmed = value.trim();
            if trimmed.is_empty()
                || trimmed.eq_ignore_ascii_case("C")
                || trimmed.eq_ignore_ascii_case("POSIX")
                || trimmed.starts_with("C.")
                || trimmed.starts_with("POSIX.")
            {
                continue;
            }
            let candidates = locale_candidates(trimmed);
            if !candidates.is_empty() {
                return candidates;
            }
        }
    }
    vec!["en_US".into(), "en-US".into()]
}

fn locale_candidates(raw: &str) -> Vec<String> {
    let base = raw.trim().split(['.', '@']).next().unwrap_or("").trim();
    if base.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    let push_unique = |list: &mut Vec<String>, item: String| {
        if !item.is_empty() && !list.contains(&item) {
            list.push(item);
        }
    };
    push_unique(&mut out, base.to_string());
    if base.contains('-') {
        push_unique(&mut out, base.replace('-', "_"));
    }
    if base.contains('_') {
        push_unique(&mut out, base.replace('_', "-"));
    }
    if let Some((lang, _)) = base.split_once(['_', '-']) {
        push_unique(&mut out, lang.to_string());
    }
    out
}

fn find_hunspell_files(
    name: &str,
    search_dirs: &[PathBuf],
) -> Option<(PathBuf, PathBuf)> {
    // Reject path traversal in language names passed on the CLI.
    if name.contains('/') || name.contains('\\') || name.contains("..") {
        return None;
    }
    for dir in search_dirs {
        let aff = dir.join(format!("{name}.aff"));
        let dic = dir.join(format!("{name}.dic"));
        if aff.is_file() && dic.is_file() {
            return Some((aff, dic));
        }
    }
    None
}

fn load_personal_words(path: &Path) -> HashSet<String> {
    let Ok(content) = fs::read_to_string(path) else {
        return HashSet::new();
    };
    content
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(normalize_word)
        .collect()
}

fn append_personal_word(
    path: &Path,
    word: &str,
) -> io::Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }
    let needs_leading_newline = if let Ok(mut existing) = fs::File::open(path) {
        let len = existing.metadata()?.len();
        if len > 0 {
            existing.seek(SeekFrom::End(-1))?;
            let mut last = [0u8; 1];
            existing.read_exact(&mut last)?;
            last[0] != b'\n'
        } else {
            false
        }
    } else {
        false
    };
    let mut file = OpenOptions::new().create(true).append(true).open(path)?;
    if needs_leading_newline {
        file.write_all(b"\n")?;
    }
    writeln!(file, "{word}")?;
    file.flush()
}

fn normalize_word(word: &str) -> String {
    let unescaped: std::borrow::Cow<'_, str> = if word.contains('\\') {
        let mut out = String::with_capacity(word.len());
        let bytes = word.as_bytes();
        let mut i = 0usize;
        while i < bytes.len() {
            if bytes[i] == b'\\'
                && i + 1 < bytes.len()
                && matches!(bytes[i + 1], b'\'' | b'-' | b'_')
            {
                out.push(bytes[i + 1] as char);
                i += 2;
            } else {
                let ch = word[i..].chars().next().expect("i < len");
                out.push(ch);
                i += ch.len_utf8();
            }
        }
        std::borrow::Cow::Owned(out)
    } else {
        std::borrow::Cow::Borrowed(word)
    };
    let decoded = if unescaped.contains('&') && unescaped.contains(';') {
        html_escape::decode_html_entities(&unescaped)
    } else {
        unescaped
    };
    let normalized: String = decoded.nfc().collect();
    if normalized.contains('\u{2019}') {
        normalized.replace('\u{2019}', "'")
    } else {
        normalized
    }
}

fn strip_possessive(word: &str) -> Option<&str> {
    word.strip_suffix("'s")
        .or_else(|| word.strip_suffix("'S"))
        .filter(|stem| stem.chars().count() >= 2)
}

fn matches_word_set(
    set: &HashSet<String>,
    word: &str,
) -> bool {
    if set.contains(word) {
        return true;
    }
    let lower = word.to_lowercase();
    if lower != word && set.contains(&lower) {
        // Accept sentence-initial capitalization or ALL-CAPS forms of a
        // lowercase dictionary entry.
        let mut chars = word.chars();
        let first_upper = chars.next().is_some_and(char::is_uppercase);
        let rest_lower = chars.clone().all(|c| !c.is_uppercase());
        let all_upper = first_upper && chars.all(|c| !c.is_lowercase());
        if (first_upper && rest_lower) || all_upper {
            return true;
        }
    }
    false
}

fn preserve_case(
    original: &str,
    suggestion: &str,
) -> String {
    let mut orig_chars = original.chars();
    let Some(first_orig) = orig_chars.next() else {
        return suggestion.to_string();
    };
    let mut sug_chars = suggestion.chars();
    let Some(first_sug) = sug_chars.next() else {
        return suggestion.to_string();
    };
    let orig_all_upper = first_orig.is_uppercase()
        && original.chars().any(char::is_alphabetic)
        && original.chars().all(|c| !c.is_lowercase());
    if orig_all_upper && suggestion.chars().all(|c| !c.is_uppercase()) {
        return suggestion.to_uppercase();
    }
    if first_orig.is_uppercase() && first_sug.is_lowercase() {
        let mut out = String::with_capacity(suggestion.len());
        for c in first_sug.to_uppercase() {
            out.push(c);
        }
        out.push_str(sug_chars.as_str());
        return out;
    }
    suggestion.to_string()
}

fn append_wordlist_suggestions(
    query: &str,
    words: &HashSet<String>,
    out: &mut Vec<String>,
) {
    if words.is_empty() {
        return;
    }
    let query_lower: Vec<char> = query.to_lowercase().chars().collect();
    let mut scored: Vec<(usize, &str)> = words
        .iter()
        .filter_map(|candidate| {
            let cand_lower: Vec<char> = candidate.to_lowercase().chars().collect();
            let max_dist = if query_lower.len() <= 4 { 1 } else { 2 };
            if query_lower.len().abs_diff(cand_lower.len()) > max_dist {
                return None;
            }
            let dist = damerau_levenshtein(&query_lower, &cand_lower);
            (dist > 0 && dist <= max_dist).then_some((dist, candidate.as_str()))
        })
        .collect();
    scored.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(b.1)));
    for (_, word) in scored.into_iter().take(8) {
        out.push(word.to_string());
    }
}

fn damerau_levenshtein(
    a: &[char],
    b: &[char],
) -> usize {
    let m = a.len();
    let n = b.len();
    let mut dp = vec![vec![0usize; n + 1]; m + 1];
    for (i, row) in dp.iter_mut().enumerate() {
        row[0] = i;
    }
    for (j, cell) in dp[0].iter_mut().enumerate() {
        *cell = j;
    }
    for i in 1..=m {
        for j in 1..=n {
            let cost = usize::from(a[i - 1] != b[j - 1]);
            let mut best = (dp[i - 1][j] + 1)
                .min(dp[i][j - 1] + 1)
                .min(dp[i - 1][j - 1] + cost);
            if i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
                best = best.min(dp[i - 2][j - 2] + 1);
            }
            dp[i][j] = best;
        }
    }
    dp[m][n]
}

#[cfg(test)]
mod tests {
    use super::DictionarySource;
    use super::SpellChecker;
    use super::SpellConfig;
    use super::load_backend;
    use super::locale_candidates;
    use super::preserve_case;

    #[test]
    fn locale_candidates_strip_encoding_and_normalize_separators() {
        assert_eq!(
            locale_candidates("en_US.UTF-8"),
            vec!["en_US", "en-US", "en"]
        );
        assert_eq!(
            locale_candidates("de-DE@euro"),
            vec!["de-DE", "de_DE", "de"]
        );
        assert!(locale_candidates("").is_empty());
    }

    #[test]
    fn preserve_case_matches_capitalized_and_uppercase_inputs() {
        assert_eq!(preserve_case("Teh", "the"), "The");
        assert_eq!(preserve_case("TEH", "the"), "THE");
        assert_eq!(preserve_case("teh", "the"), "the");
        assert_eq!(preserve_case("engish", "English"), "English");
    }

    #[test]
    fn personal_dictionary_persists_and_session_ignore_stays_in_memory() {
        let dir = tempfile::tempdir().unwrap();
        let dict_path = dir.path().join("md-edit").join("dictionary.txt");

        let mut checker =
            SpellChecker::with_test_words(["hello", "world"], Some(dict_path.clone()));
        assert!(checker.check("hello"));
        assert!(checker.check("Hello"));
        assert!(checker.check("world's"));
        assert!(!checker.check("ratatui"));
        assert!(!checker.check("tempword"));

        checker.add_to_dictionary("ratatui").unwrap();
        assert!(checker.check("ratatui"));
        assert!(checker.check("Ratatui"));

        checker.ignore_in_session("tempword");
        assert!(checker.check("tempword"));
        assert!(checker.check("Tempword"));

        // A fresh instance reloads persisted words but not session-ignored
        // ones.
        let mut reloaded =
            SpellChecker::with_test_words(["hello", "world"], Some(dict_path.clone()));
        assert!(reloaded.check("ratatui"));
        assert!(reloaded.check("Ratatui"));
        assert!(!reloaded.check("tempword"));
        let saved = std::fs::read_to_string(&dict_path).unwrap();
        assert_eq!(saved, "ratatui\n");
    }

    #[test]
    fn hunspell_backend_loads_from_search_dir_checks_suggests_and_adds_words() {
        let dir = tempfile::tempdir().unwrap();
        let aff = "SET UTF-8\nTRY esianrtolcdugmphbyfvkwz\nSFX S Y 1\nSFX S 0 s .\n";
        let dic = "3\nhello/S\nworld/S\ncat/S\n";
        std::fs::write(dir.path().join("en_US.aff"), aff).unwrap();
        std::fs::write(dir.path().join("en_US.dic"), dic).unwrap();

        let backend = load_backend(
            Some("en-US"),
            &[dir.path().to_path_buf()],
            &Default::default(),
        )
        .unwrap();
        assert!(matches!(backend, super::Backend::Hunspell { ref lang, .. } if lang == "en_US"));

        let dict_path = dir.path().join("personal.txt");
        let mut checker =
            SpellChecker::from_hunspell_str(aff, dic, "en_US", Some(dict_path)).unwrap();
        assert_eq!(checker.source(), DictionarySource::Hunspell("en_US".into()));
        assert!(checker.check("hello"));
        assert!(checker.check("hellos"));
        assert!(!checker.check("helo"));

        let suggestions = checker.suggest("helo", 5);
        assert!(
            suggestions.iter().any(|s| s == "hello"),
            "got {suggestions:?}"
        );

        assert!(!checker.check("mdedit"));
        checker.add_to_dictionary("mdedit").unwrap();
        assert!(checker.check("mdedit"));
    }

    #[test]
    fn missing_explicit_language_returns_error() {
        let dir = tempfile::tempdir().unwrap();
        let err = load_backend(
            Some("zz_ZZ"),
            &[dir.path().to_path_buf()],
            &Default::default(),
        )
        .err()
        .expect("missing explicit language should fail");
        assert_eq!(err.kind(), std::io::ErrorKind::NotFound);
    }

    #[test]
    fn disabled_config_starts_unloaded_and_toggles_cleanly() {
        let mut checker = SpellChecker::from_config(SpellConfig {
            enabled: false,
            lang: None,
            personal_dict_path: None,
        })
        .unwrap();
        assert!(!checker.is_enabled());
        assert_eq!(checker.source(), DictionarySource::Unloaded);
        assert!(checker.check("mispelled"));

        // Failing to load an explicit missing language on toggle keeps
        // spellchecking disabled instead of leaving it enabled & unloaded.
        let mut missing = SpellChecker::from_config(SpellConfig {
            enabled: false,
            lang: Some("zz_ZZ".into()),
            personal_dict_path: None,
        })
        .unwrap();
        assert!(!missing.is_enabled());
        assert!(missing.toggle().is_err());
        assert!(!missing.is_enabled());
        assert_eq!(missing.source(), DictionarySource::Unloaded);
    }

    #[test]
    fn embedded_english_dictionary_checks_and_suggests_misspellings() {
        let mut checker = SpellChecker::lazy(SpellConfig {
            enabled: true,
            lang: None,
            personal_dict_path: None,
        });
        checker.backend = super::Backend::Embedded(super::FstDictionary::curated());
        checker.personal_loaded = true;

        assert!(checker.check("hello"));
        assert!(checker.check("don't"));
        assert!(checker.check("don\u{2019}t"));
        assert!(checker.check("editor's"));
        assert!(!checker.check("mispelled"));

        let suggestions = checker.suggest("mispelled", 5);
        assert!(
            suggestions.iter().any(|s| s == "misspelled"),
            "expected 'misspelled' in {suggestions:?}"
        );
        // Entity-encoded initial capital preserves capitalization in
        // suggestions.
        let cap_suggestions = checker.suggest("&#72;elo", 5);
        assert!(
            cap_suggestions.iter().any(|s| s == "Hello"),
            "expected capitalized 'Hello' in {cap_suggestions:?}"
        );
    }

    #[test]
    fn hunspell_loader_decodes_legacy_iso8859_1_and_matches_nfd_words() {
        let dir = tempfile::tempdir().unwrap();
        // `caf\xe9` in ISO-8859-1 is "café" (invalid UTF-8 if read raw).
        let aff = b"SET ISO8859-1\nTRY esianrtolcdugmphbyfvkwz\xe9\n";
        let dic = b"2\ncaf\xe9\nna\xefve\n";
        std::fs::write(dir.path().join("fr_FR.aff"), aff).unwrap();
        std::fs::write(dir.path().join("fr_FR.dic"), dic).unwrap();

        let backend = load_backend(
            Some("fr_FR"),
            &[dir.path().to_path_buf()],
            &Default::default(),
        )
        .unwrap();
        let mut checker = SpellChecker {
            enabled: true,
            requested_lang: None,
            personal_dict_path: None,
            backend,
            personal_words: Default::default(),
            session_ignored: Default::default(),
            personal_loaded: true,
        };

        assert!(checker.check("caf\u{00e9}"));
        assert!(checker.check("cafe\u{0301}"));
        assert!(checker.check("na\u{00ef}ve"));
        assert!(!checker.check("cafe"));
        let suggestions = checker.suggest("cafe", 5);
        assert!(
            suggestions.iter().any(|s| s == "caf\u{00e9}"),
            "expected 'café' in {suggestions:?}"
        );
    }

    #[test]
    fn hunspell_search_dirs_includes_data_dir_and_home_dirs() {
        use std::path::PathBuf;

        let dirs = super::hunspell_search_dirs_from(
            None,
            Some(PathBuf::from("/tmp/xdg-data")),
            Some(PathBuf::from("/tmp/home-user")),
        );
        assert!(dirs.contains(&PathBuf::from("/tmp/xdg-data/hunspell")));
        assert!(dirs.contains(&PathBuf::from("/tmp/home-user/.hunspell")));
    }

    #[test]
    fn set_lang_switches_hunspell_dict_and_preserves_state_on_error() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("de_DE.aff"), "SET UTF-8\n").unwrap();
        std::fs::write(dir.path().join("de_DE.dic"), "2\nHallo\nWelt\n").unwrap();
        let personal = dir.path().join("dictionary.txt");
        std::fs::write(&personal, "customterm\n").unwrap();

        let mut checker = SpellChecker::lazy(SpellConfig {
            enabled: true,
            lang: None,
            personal_dict_path: Some(personal),
        });
        let dirs = vec![dir.path().to_path_buf()];

        checker
            .set_lang_in_dirs(Some(" de_DE ".into()), &dirs)
            .unwrap();
        assert_eq!(checker.requested_lang(), Some("de_DE"));
        assert_eq!(checker.source(), DictionarySource::Hunspell("de_DE".into()));
        assert!(checker.check("Hallo"));
        assert!(checker.check("customterm"));
        assert!(!checker.check("hello"));

        // Failing to switch preserves the active de_DE dictionary.
        assert!(
            checker
                .set_lang_in_dirs(Some("zz_MISSING".into()), &dirs)
                .is_err()
        );
        assert_eq!(checker.requested_lang(), Some("de_DE"));
        assert_eq!(checker.source(), DictionarySource::Hunspell("de_DE".into()));
        assert!(checker.check("Hallo"));

        // Setting blank language resets to automatic mode.
        checker.set_lang_in_dirs(Some("   ".into()), &dirs).unwrap();
        assert_eq!(checker.requested_lang(), None);
    }
}
