//! Process documents: the file set, the chunking rule and the glob matcher.
//!
//! Shared by the index builder and the scan fallback, so both answer with the
//! same chunks and the same refs. A docs source is recursive markdown; a file
//! is split at level-1..3 headings outside fenced code blocks.

use crate::recall::config::SourceConfig;
use std::path::{Path, PathBuf};

/// Default include when the source names none.
pub const DEFAULT_INCLUDE: [&str; 1] = ["**/*.md"];
/// Default excludes when the source names none: retired and discarded notes
/// must not silently re-enter retrieval.
pub const DEFAULT_EXCLUDES: [&str; 2] = ["_archive/**", "_trash/**"];
/// A chunk larger than this is split at the last line boundary below it.
pub const MAX_CHUNK_BYTES: usize = 4096;

/// One heading chunk inside a file: byte span plus the title path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Chunk {
    pub start: usize,
    pub end: usize,
    pub title: String,
}

/// POSIX-ish glob, case-insensitive so `**/*.md` also matches `手册.MD` on
/// case-insensitive file systems. `**` crosses `/`, `*` and `?` do not.
///
/// Iterative dynamic programming over `(pattern position, path position)`:
/// worst-case `O(pattern × path)` time and space. The recursive backtracking
/// matcher this replaces went exponential on patterns such as
/// `*a*a*a*a*…b` against a non-matching path, hanging the scan.
pub fn glob_match(pattern: &str, path: &str) -> bool {
    let pattern = pattern.to_lowercase();
    let path = path.to_lowercase();
    let p = pattern.as_bytes();
    let s = path.as_bytes();
    let plen = p.len();
    let slen = s.len();
    // `table[i][j]`: `p[i..]` matches `s[j..]`. Row `plen` is the empty
    // pattern, which matches only the empty suffix. Every transition from
    // `(i, j)` targets a later row and a `j` that never decreases, so filling
    // rows from the end (each row right to left) only reads entries already
    // computed.
    let mut table: Vec<Vec<bool>> = vec![vec![false; slen + 1]; plen + 1];
    table[plen][slen] = true;
    // Per-row helpers, folded once the row's cells are complete:
    // `suff[i][j]`  — any `k in [j, slen]` with `table[i][k]` (bare `**`);
    // `slash[i][j]` — any `k in [j, slen)` with `s[k] == b'/'` and
    //                 `table[i][k + 1]` (`**/`: rest starts behind a boundary);
    // `count[i][j]` — true cells in `table[i][j..]`, so any inclusive cell
    //                 range is a subtraction (one-segment `*`).
    let mut suff: Vec<Vec<bool>> = vec![vec![false; slen + 1]; plen + 1];
    let mut slash: Vec<Vec<bool>> = vec![vec![false; slen + 1]; plen + 1];
    let mut count: Vec<Vec<u32>> = vec![vec![0; slen + 2]; plen + 1];
    let fill_helpers = |table: &[Vec<bool>],
                        suff: &mut [Vec<bool>],
                        slash: &mut [Vec<bool>],
                        count: &mut [Vec<u32>],
                        row: usize| {
        for j in (0..=slen).rev() {
            suff[row][j] = table[row][j] || (j < slen && suff[row][j + 1]);
            // A boundary at or after `j`: this position, or a later one.
            slash[row][j] =
                (j < slen && s[j] == b'/' && table[row][j + 1]) || (j < slen && slash[row][j + 1]);
            count[row][j] = count[row][j + 1] + u32::from(table[row][j]);
        }
    };
    fill_helpers(&table, &mut suff, &mut slash, &mut count, plen);
    for i in (0..plen).rev() {
        for j in (0..=slen).rev() {
            table[i][j] = match p[i] {
                b'*' if p.get(i + 1) == Some(&b'*') => {
                    let rest = i + 2;
                    if rest == plen {
                        // Trailing `**`: matches everything, including nothing.
                        true
                    } else if p[rest] == b'/' {
                        // `**/`: the rest matches here, or at any later
                        // position that sits just behind a `/`.
                        table[rest + 1][j] || slash[rest + 1][j]
                    } else {
                        suff[rest][j]
                    }
                }
                b'*' => {
                    // One segment: `s[j..k]` must not cross a `/`, so the
                    // first slash at or after `j` caps `k`.
                    let end = match s[j..].iter().position(|byte| *byte == b'/') {
                        Some(offset) => j + offset,
                        None => slen,
                    };
                    count[i + 1][j] > count[i + 1][end + 1]
                }
                b'?' => j < slen && s[j] != b'/' && table[i + 1][j + 1],
                byte => j < slen && s[j] == byte && table[i + 1][j + 1],
            };
        }
        fill_helpers(&table, &mut suff, &mut slash, &mut count, i);
    }
    table[0][0]
}

fn collect_files(root: &Path, out: &mut Vec<PathBuf>) -> std::io::Result<()> {
    let entries = std::fs::read_dir(root)?;
    let mut paths: Vec<(PathBuf, bool)> = Vec::new();
    for entry in entries {
        let entry = entry?;
        let file_type = entry.file_type()?;
        // Never leave the root through a link: `file_type()` misses Windows
        // junctions/mount points (reparse points that are not symlinks), so
        // the raw attribute decides (INV-R2).
        if crate::recall::port::reader::is_link_or_reparse(&entry.metadata()?) {
            continue;
        }
        paths.push((entry.path(), file_type.is_dir()));
    }
    paths.sort();
    for (path, is_dir) in paths {
        if is_dir {
            collect_files(&path, out)?;
        } else {
            out.push(path);
        }
    }
    Ok(())
}

/// Whether a root-relative path belongs to the docs file set. Search and
/// readback both call this rule so a forged ref cannot bypass hidden-segment or
/// include/exclude filtering.
pub fn admit_rel_path(rel_path: &str, include: &[String], exclude: &[String]) -> bool {
    let rel = rel_path.replace('\\', "/");
    if rel.split('/').any(|part| part.starts_with('.')) {
        return false;
    }
    let included = if include.is_empty() {
        DEFAULT_INCLUDE
            .iter()
            .any(|pattern| glob_match(pattern, &rel))
    } else {
        include.iter().any(|pattern| glob_match(pattern, &rel))
    };
    if !included {
        return false;
    }
    if exclude.is_empty() {
        !DEFAULT_EXCLUDES
            .iter()
            .any(|pattern| glob_match(pattern, &rel))
    } else {
        !exclude.iter().any(|pattern| glob_match(pattern, &rel))
    }
}

/// The docs markdown set: recursive, hidden segments skipped, `include`
/// (default `**/*.md`) then `exclude` (default `_archive/**`, `_trash/**`).
/// Patterns are matched against the path relative to the source root.
pub fn files(source: &SourceConfig) -> std::io::Result<Vec<(String, PathBuf)>> {
    files_at(&source.root, &source.include, &source.exclude)
}

/// The same set against an explicit root (a strict-snapshot copy) with the
/// source's own patterns.
pub fn files_at(
    root: &str,
    include: &[String],
    exclude: &[String],
) -> std::io::Result<Vec<(String, PathBuf)>> {
    let root = Path::new(root);
    if !root.is_dir() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!("docs root cannot be read: {}", root.display()),
        ));
    }
    let mut paths = Vec::new();
    collect_files(root, &mut paths)?;
    let root_str = root.to_string_lossy().replace('\\', "/");
    let root_trimmed = root_str.trim_end_matches('/');
    let mut files = Vec::new();
    for path in paths {
        let rel = path
            .to_string_lossy()
            .replace('\\', "/")
            .strip_prefix(&format!("{root_trimmed}/"))
            .map(str::to_string);
        let Some(rel) = rel else {
            continue;
        };
        if !admit_rel_path(&rel, include, exclude) {
            continue;
        }
        files.push((rel, path));
    }
    files.sort();
    Ok(files)
}

/// The file's display title: its first `# ` heading, else the file stem.
pub fn file_title(rel: &str, body: &str) -> String {
    for line in body.lines().take(40) {
        let trimmed = line.trim_start();
        if let Some(rest) = trimmed.strip_prefix("# ") {
            let title = rest.trim();
            if !title.is_empty() {
                return title.to_string();
            }
        }
    }
    Path::new(rel)
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or(rel)
        .to_string()
}

fn section_title(file_title: &str, stack: &[(usize, String)]) -> String {
    // The H1 usually repeats the file title; do not print it twice.
    let mut parts: Vec<&str> = stack.iter().map(|(_, text)| text.as_str()).collect();
    if parts
        .first()
        .map(|part| *part == file_title)
        .unwrap_or(false)
    {
        parts.remove(0);
    }
    if parts.is_empty() {
        return file_title.to_string();
    }
    format!("{file_title} \u{203a} {}", parts.join(" \u{203a} "))
}

/// A fence line: three or more backticks or tildes, optionally followed by an
/// info string (which only matters on the opening line).
fn fence_marker(trimmed: &str) -> Option<(char, usize, bool)> {
    let first = trimmed.chars().next()?;
    if first != '`' && first != '~' {
        return None;
    }
    let run = trimmed.chars().take_while(|ch| *ch == first).count();
    if run < 3 {
        return None;
    }
    let rest = trimmed[run..].trim();
    Some((first, run, rest.is_empty()))
}

/// Split one markdown body into heading chunks, ignoring headings inside
/// fenced code blocks and splitting oversized sections at line boundaries.
pub fn chunks(body: &str, file_title: &str) -> Vec<Chunk> {
    let mut sections: Vec<Chunk> = Vec::new();
    // Open fence: marker character and length; a closing fence uses the same
    // character, at least the same length, and no info string.
    let mut fence: Option<(char, usize)> = None;
    let mut current_start = 0usize;
    let mut stack: Vec<(usize, String)> = Vec::new();
    let mut offset = 0usize;
    for line in body.split_inclusive('\n') {
        let start = offset;
        offset += line.len();
        let text = line.trim_end_matches(['\r', '\n']);
        let trimmed = text.trim_start();
        if let Some((character, run, bare)) = fence_marker(trimmed) {
            match fence {
                Some((open, open_len)) if character == open && run >= open_len && bare => {
                    fence = None;
                }
                None => fence = Some((character, run)),
                _ => {}
            }
            continue;
        }
        if fence.is_some() {
            continue;
        }
        let level = trimmed.chars().take_while(|ch| *ch == '#').count();
        if !(1..=3).contains(&level) || trimmed.chars().nth(level) != Some(' ') {
            continue;
        }
        let heading = trimmed[level..].trim().to_string();
        if start > current_start {
            sections.push(Chunk {
                start: current_start,
                end: start,
                title: section_title(file_title, &stack),
            });
        }
        while stack
            .last()
            .map(|(open_level, _)| *open_level >= level)
            .unwrap_or(false)
        {
            stack.pop();
        }
        stack.push((level, heading));
        current_start = start;
    }
    sections.push(Chunk {
        start: current_start,
        end: body.len(),
        title: section_title(file_title, &stack),
    });

    let mut chunks = Vec::new();
    for section in sections {
        let mut start = section.start;
        while start < section.end {
            let mut end = (start + MAX_CHUNK_BYTES).min(section.end);
            if end < section.end {
                if let Some(position) = body.as_bytes()[start..end]
                    .iter()
                    .rposition(|byte| *byte == b'\n')
                {
                    if position > 0 {
                        end = start + position + 1;
                    }
                }
            }
            while end > start && !body.is_char_boundary(end) {
                end -= 1;
            }
            if end > start {
                chunks.push(Chunk {
                    start,
                    end,
                    title: section.title.clone(),
                });
            }
            start = end;
        }
    }
    chunks.retain(|chunk| !body[chunk.start..chunk.end].trim().is_empty());
    chunks
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn glob_is_case_insensitive_and_segment_aware() {
        assert!(glob_match("**/*.md", "a.md"));
        assert!(glob_match("**/*.md", "x/y/a.md"));
        assert!(glob_match("**/*.md", "x/手册.MD"));
        assert!(!glob_match("*.md", "x/a.md"));
        assert!(glob_match("_archive/**", "_archive/a/b.md"));
        assert!(!glob_match("_archive/**", "archive/a.md"));
    }

    #[test]
    fn headings_inside_fences_do_not_split() {
        let body = "# T\n\n```txt\n## not a heading\n```\n## Real\nbody\n";
        let chunks = chunks(body, "T");
        assert_eq!(chunks.len(), 2, "{chunks:?}");
        assert!(chunks[1].title.contains("Real"));
    }

    #[test]
    fn an_unclosed_fence_keeps_the_rest_as_one_section() {
        let body = "# T\n```\n## still code\n";
        let chunks = chunks(body, "T");
        assert_eq!(chunks.len(), 1, "{chunks:?}");
    }

    /// The pre-DP matcher, kept verbatim as the semantics oracle: the
    /// iterative table must answer identically on every case below.
    fn reference_glob_match(pattern: &str, path: &str) -> bool {
        let pattern = pattern.to_lowercase();
        let path = path.to_lowercase();
        fn matches(p: &[u8], s: &[u8]) -> bool {
            if p.is_empty() {
                return s.is_empty();
            }
            if p[0] == b'*' {
                if p.get(1) == Some(&b'*') {
                    let mut rest = &p[2..];
                    if rest.first() == Some(&b'/') {
                        rest = &rest[1..];
                        if matches(rest, s) {
                            return true;
                        }
                        for (index, byte) in s.iter().enumerate() {
                            if *byte == b'/' && matches(rest, &s[index + 1..]) {
                                return true;
                            }
                        }
                        return false;
                    }
                    if rest.is_empty() {
                        return true;
                    }
                    return (0..=s.len()).any(|index| matches(rest, &s[index..]));
                }
                let rest = &p[1..];
                for index in 0..=s.len() {
                    if index > 0 && s[index - 1] == b'/' {
                        break;
                    }
                    if matches(rest, &s[index..]) {
                        return true;
                    }
                }
                return false;
            }
            if p[0] == b'?' {
                return !s.is_empty() && s[0] != b'/' && matches(&p[1..], &s[1..]);
            }
            !s.is_empty() && s[0] == p[0] && matches(&p[1..], &s[1..])
        }
        matches(pattern.as_bytes(), path.as_bytes())
    }

    #[test]
    fn dp_matches_the_reference_semantics_on_every_glob_shape() {
        let patterns = [
            "**/*.md",
            "*.md",
            "**/a/**/b.md",
            "_archive/**",
            "**",
            "**/**",
            "**/",
            "a**b",
            "a*b*c",
            "*a*a*a*b",
            "?a?.md",
            "notes/202?.md",
            "手册/**",
            "**/手册/**",
            "a",
            "",
            "**a",
            "a/**",
        ];
        let paths = [
            "a.md",
            "x/y/a.md",
            "x/手册.MD",
            "_archive/a/b.md",
            "archive/a.md",
            "",
            "a",
            "a/",
            "a/b/c.md",
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaab",
            "notes/2024.md",
            "notes/2024.txt",
            "手册/正文.md",
            "a/xb/yc",
            "b",
        ];
        for pattern in patterns {
            for path in paths {
                assert_eq!(
                    glob_match(pattern, path),
                    reference_glob_match(pattern, path),
                    "dp/reference mismatch: pattern {pattern:?} path {path:?}"
                );
            }
        }
    }

    #[test]
    fn an_adversarial_star_chain_returns_instead_of_backtracking_forever() {
        // 20 stars × non-matching tail: the recursive matcher tried 2^N
        // alignments; the DP answers in O(pattern × path). The reference is
        // deliberately not consulted here — it is the exponential oracle.
        let pattern = "*a".repeat(20) + "b";
        let path = "c".repeat(400);
        assert!(!glob_match(&pattern, &path));
        assert!(glob_match(
            &pattern,
            &format!("{}{}b", "c".repeat(200), "a".repeat(20))
        ));
    }
}
