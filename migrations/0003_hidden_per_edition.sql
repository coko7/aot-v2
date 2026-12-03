-- Players hidden from one edition's leaderboard. Replaces users.hidden, which hid a player from every edition.
CREATE TABLE hidden_players (
    user_id INTEGER NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    edition INTEGER NOT NULL,
    PRIMARY KEY (user_id, edition)
);

-- Players hidden so far stay hidden in every edition that exists today.
INSERT INTO hidden_players (user_id, edition)
SELECT id, edition FROM users, (SELECT 2025 AS edition UNION ALL SELECT 2026) WHERE hidden = 1;

ALTER TABLE users DROP COLUMN hidden;
