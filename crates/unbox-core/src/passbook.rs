//! The password book: passwords that opened archives before, with how often each one
//! did. They are tried automatically (most used first) before the user is asked. The
//! Windows side stores the book encrypted for the current user (DPAPI).

use serde::{Deserialize, Serialize};

/// At most this many remembered passwords are tried automatically.
pub const GUESS_LIMIT: usize = 30;
/// The book keeps at most this many passwords; the least used fall off.
pub const CAPACITY: usize = 200;

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    pub password: String,
    /// Successful uses.
    pub uses: u32,
    /// Unix time of the last successful use.
    pub last_used: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PasswordBook {
    pub entries: Vec<Entry>,
}

impl PasswordBook {
    /// Most used first; among equals, the most recent first.
    pub fn sort(&mut self) {
        self.entries.sort_by(|a, b| b.uses.cmp(&a.uses).then(b.last_used.cmp(&a.last_used)));
    }

    /// The passwords to try automatically, best first.
    pub fn ranked(&self, limit: usize) -> Vec<String> {
        let mut book = self.clone();
        book.sort();
        book.entries.into_iter().take(limit).map(|e| e.password).collect()
    }

    pub fn contains(&self, password: &str) -> bool {
        self.entries.iter().any(|e| e.password == password)
    }

    /// Count one successful use of `password`. A password not in the book is added only
    /// with `add` (the user typed it); guesses derived from names are not worth keeping.
    /// Returns whether the book changed.
    pub fn record(&mut self, password: &str, now: u64, add: bool) -> bool {
        if password.is_empty() {
            return false;
        }
        match self.entries.iter_mut().find(|e| e.password == password) {
            Some(entry) => {
                entry.uses = entry.uses.saturating_add(1);
                entry.last_used = now;
            }
            None if add => self.entries.push(Entry { password: password.to_string(), uses: 1, last_used: now }),
            None => return false,
        }
        self.sort();
        self.trim(password);
        true
    }

    /// Add a password the user entered in the book window (no uses yet). Returns `false`
    /// when it is empty or already in the book.
    pub fn add(&mut self, password: &str, now: u64) -> bool {
        if password.is_empty() || self.contains(password) {
            return false;
        }
        self.entries.push(Entry { password: password.to_string(), uses: 0, last_used: now });
        self.sort();
        self.trim(password);
        true
    }

    /// Keep the book within `CAPACITY` by dropping the least used entries, never `keep`
    /// (the password just added or used, which a full book would otherwise drop at once).
    fn trim(&mut self, keep: &str) {
        while self.entries.len() > CAPACITY {
            match self.entries.iter().rposition(|e| e.password != keep) {
                Some(last) => self.entries.remove(last),
                None => break,
            };
        }
    }

    pub fn remove(&mut self, password: &str) -> bool {
        let before = self.entries.len();
        self.entries.retain(|e| e.password != password);
        before != self.entries.len()
    }
}

/// Automatic guesses in the order they are tried: the archive's own name first (the
/// most specific), then the remembered passwords, then the folder names.
pub fn merge_guesses(name_guesses: &[String], remembered: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let (first, rest) = name_guesses.split_first().map_or((None, &[][..]), |(f, r)| (Some(f), r));
    for candidate in first.into_iter().chain(remembered).chain(rest) {
        if !candidate.is_empty() && !out.contains(candidate) {
            out.push(candidate.clone());
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_and_ranks() {
        let mut book = PasswordBook::default();
        assert!(!book.record("guessed", 1, false), "name guesses are not added");
        assert!(book.record("a", 1, true));
        assert!(book.record("b", 2, true));
        assert!(book.record("b", 3, false));
        assert!(book.record("c", 4, true));
        assert_eq!(book.ranked(10), vec!["b", "c", "a"]);
        assert_eq!(book.entries[0].uses, 2);
        assert!(book.remove("c"));
        assert_eq!(book.ranked(1), vec!["b"]);
    }

    #[test]
    fn capacity_drops_least_used() {
        let mut book = PasswordBook::default();
        for i in 0..CAPACITY + 5 {
            book.record(&format!("p{i}"), i as u64, true);
        }
        assert_eq!(book.entries.len(), CAPACITY);
    }

    #[test]
    fn full_book_keeps_the_new_password() {
        let mut book = PasswordBook::default();
        for i in 0..CAPACITY {
            book.record(&format!("p{i}"), i as u64, true);
            book.record(&format!("p{i}"), i as u64, false);
        }
        assert!(book.record("typed", 999, true));
        assert_eq!(book.entries.len(), CAPACITY);
        assert!(book.contains("typed"));
        assert!(!book.contains("p0"), "the least used, oldest entry makes room");

        assert!(book.add("manual", 1000));
        assert_eq!(book.entries.len(), CAPACITY);
        assert!(book.contains("manual"));
        assert!(!book.add("manual", 1001), "already in the book");
        assert!(!book.add("", 1001));
    }

    #[test]
    fn merge_order() {
        let names = vec!["movie".to_string(), "folder".to_string(), "movie".to_string()];
        let book = vec!["www.site.com".to_string(), "folder".to_string()];
        assert_eq!(merge_guesses(&names, &book), vec!["movie", "www.site.com", "folder"]);
        assert_eq!(merge_guesses(&[], &book), vec!["www.site.com", "folder"]);
    }
}
