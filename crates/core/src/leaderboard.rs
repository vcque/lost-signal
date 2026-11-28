use serde::{Deserialize, Serialize};

use crate::types::GameOver;

#[derive(Clone, Serialize, Deserialize, Debug)]
pub struct Leaderboard {
    entries: Vec<LeaderboardEntry>,
}

impl Leaderboard {
    pub fn new() -> Self {
        Self { entries: vec![] }
    }

    pub fn add(&mut self, entry: LeaderboardEntry) {
        self.entries.push(entry);
        self.entries.sort_by_key(|e| e.gameover.score);
    }

    pub fn top_entries(&self, n: usize) -> &[LeaderboardEntry] {
        let end = n.min(self.entries.len());
        &self.entries[self.entries.len().saturating_sub(end)..]
    }
}

impl Default for Leaderboard {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Clone, Serialize, Deserialize, Debug)]
pub struct LeaderboardEntry {
    pub name: String,
    pub gameover: GameOver,
}

impl LeaderboardEntry {
    pub const NAME_MAX_CHARS: usize = 8;

    pub fn new(name: String, gameover: &GameOver) -> Self {
        // Truncate on chars: String::truncate panics if the cut is inside a multi-byte char
        let name = name.chars().take(Self::NAME_MAX_CHARS).collect();
        LeaderboardEntry {
            name,
            gameover: gameover.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::GameOverStatus;

    #[test]
    fn name_is_truncated_on_char_boundaries() {
        let gameover = GameOver::new(0, GameOverStatus::Win, 0);
        let entry = LeaderboardEntry::new("aéééééééé".to_string(), &gameover);
        assert_eq!(entry.name, "aééééééé");
    }
}
