//! Helpers shared by the tests (not compiled into the real server).

use sqlx::PgPool;
use uuid::Uuid;

/// Insert a customer directly (no password work) and return its id.
pub async fn insert_user(pool: &PgPool) -> Uuid {
    let id = Uuid::new_v4();
    sqlx::query("INSERT INTO users (id, email, password_hash, created_at) VALUES ($1, $2, 'x', 0)")
        .bind(id)
        .bind(format!("{id}@test.example"))
        .execute(pool)
        .await
        .unwrap();
    id
}
