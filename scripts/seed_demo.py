#!/usr/bin/env python3
"""Create a small demo SQLite database for trying pgrs.

Usage: python3 scripts/seed_demo.py [path]   (default: ./pgrs-demo.db)
"""
import os
import random
import sqlite3
import sys

path = sys.argv[1] if len(sys.argv) > 1 else "pgrs-demo.db"
if os.path.exists(path):
    os.remove(path)

conn = sqlite3.connect(path)
conn.executescript(
    """
    CREATE TABLE users (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        name TEXT NOT NULL,
        email TEXT UNIQUE NOT NULL,
        active INTEGER NOT NULL DEFAULT 1,
        balance REAL NOT NULL DEFAULT 0,
        bio TEXT,
        created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP
    );
    CREATE TABLE orders (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        user_id INTEGER NOT NULL REFERENCES users(id),
        status TEXT NOT NULL,
        total REAL NOT NULL,
        placed_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP
    );
    CREATE VIEW active_users AS
        SELECT id, name, email, balance FROM users WHERE active = 1;
    CREATE INDEX idx_orders_user ON orders(user_id);
    """
)

names = [
    "Ada Lovelace", "Grace Hopper", "张三", "李雷", "Bob O'Reilly", "Carol",
    "Dmitri", "Eve", "Fatima", "George", "Hana", "Ivan", "Julia", "Kai",
    "Lena", "Mallory", "Nadia", "Oscar",
]
rng = random.Random(42)
for i, name in enumerate(names):
    conn.execute(
        "INSERT INTO users (name, email, active, balance, bio) VALUES (?, ?, ?, ?, ?)",
        (
            name,
            f"user{i + 1}@example.com",
            1 if i % 4 else 0,
            round(rng.uniform(0, 5000), 2),
            "长期客户" if name == "张三" else ("Pioneer of computing" if name == "Ada Lovelace" else None),
        ),
    )

statuses = ["pending", "paid", "shipped", "cancelled"]
for _ in range(150):
    conn.execute(
        "INSERT INTO orders (user_id, status, total) VALUES (?, ?, ?)",
        (rng.randint(1, len(names)), rng.choice(statuses), round(rng.uniform(5, 999), 2)),
    )

conn.commit()
print(f"Created {path}: {len(names)} users, 150 orders")
conn.close()
