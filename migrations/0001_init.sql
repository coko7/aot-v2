-- One row per player. `provider` + `subject` identify the login method:
-- for OAuth it is the provider's user id, for 'password' it is the private login name.
CREATE TABLE users (
    id            INTEGER PRIMARY KEY,
    name          TEXT    NOT NULL UNIQUE COLLATE NOCASE, -- public display name
    provider      TEXT    NOT NULL CHECK (provider IN ('password', 'discord', 'github', 'microsoft')),
    subject       TEXT    NOT NULL COLLATE NOCASE,
    account_name  TEXT    NOT NULL,                       -- shown only to the user on their profile
    password_hash TEXT,
    hidden        INTEGER NOT NULL DEFAULT 0,
    created_at    TEXT    NOT NULL,
    UNIQUE (provider, subject)
);

-- One picture per edition day. `answer_minutes` is the local time the photo was taken (0..1439).
CREATE TABLE pictures (
    edition        INTEGER NOT NULL,
    day            INTEGER NOT NULL CHECK (day BETWEEN 1 AND 25),
    file           TEXT    NOT NULL,
    answer_minutes INTEGER NOT NULL CHECK (answer_minutes BETWEEN 0 AND 1439),
    date_hint      TEXT    NOT NULL DEFAULT '',
    location_hint  TEXT    NOT NULL DEFAULT '',
    PRIMARY KEY (edition, day)
);

-- Scores are not stored: they are computed from the guess, the picture and the edition's scoring rules.
CREATE TABLE guesses (
    user_id       INTEGER NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    edition       INTEGER NOT NULL,
    day           INTEGER NOT NULL,
    guess_minutes INTEGER NOT NULL CHECK (guess_minutes BETWEEN 0 AND 1439),
    created_at    TEXT    NOT NULL,
    PRIMARY KEY (user_id, edition, day),
    FOREIGN KEY (edition, day) REFERENCES pictures (edition, day)
);
