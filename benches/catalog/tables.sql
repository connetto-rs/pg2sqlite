CREATE TABLE users (
    id INTEGER PRIMARY KEY,
    name TEXT,
    email TEXT,
    active BOOLEAN,
    updated_at TIMESTAMPTZ
);
CREATE TABLE orders (
    id INTEGER PRIMARY KEY,
    user_id INTEGER,
    total NUMERIC(10, 2),
    status TEXT
);
CREATE TABLE archived_users (
    id INTEGER PRIMARY KEY,
    name TEXT,
    email TEXT
);
CREATE TABLE nums (n INTEGER NOT NULL);
