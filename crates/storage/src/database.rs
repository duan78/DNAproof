//! Connexion aux bases de données : SQLite ou PostgreSQL.
//!
//! Les deux bases sont pilotées par le même code, avec les mêmes requêtes à paramètres
//! numérotés (`$1`, `$2`…), que SQLite accepte comme PostgreSQL.

use crate::repository::{BATCH_SIZE, POSTGRES_BATCH_SIZE};
use sqlx::postgres::{PgPoolOptions, Postgres};
use sqlx::sqlite::{Sqlite, SqliteConnectOptions, SqlitePoolOptions};
use sqlx::Pool;
use std::fmt::Write as _;
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;
use tracing::info;
use uuid::Uuid;

use crate::StorageError;

/// Combien de temps une écriture attend que la base SQLite soit libre.
const BUSY_TIMEOUT: Duration = Duration::from_secs(30);

/// Base de données utilisée.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DatabaseType {
    Sqlite,
    Postgres,
}

/// Paramètres de connexion.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DatabaseConfig {
    pub db_type: DatabaseType,
    /// Chemin d'un fichier SQLite, `:memory:`, ou URL PostgreSQL.
    pub connection_string: String,
    /// Nombre maximal de connexions ouvertes.
    pub max_connections: u32,
}

impl DatabaseConfig {
    /// Base SQLite dans un fichier.
    pub fn sqlite(path: impl Into<String>) -> Self {
        Self {
            db_type: DatabaseType::Sqlite,
            connection_string: path.into(),
            max_connections: 5,
        }
    }

    /// Base PostgreSQL, par URL (`postgres://utilisateur:mot_de_passe@hote/base`).
    pub fn postgres(url: impl Into<String>) -> Self {
        Self {
            db_type: DatabaseType::Postgres,
            connection_string: url.into(),
            max_connections: 5,
        }
    }

    /// Vérifie la cohérence des paramètres.
    pub fn validate(&self) -> crate::Result<()> {
        if self.connection_string.trim().is_empty() {
            return Err(crate::StorageError::ConfigError(
                "chaîne de connexion vide".to_string(),
            ));
        }
        if self.max_connections == 0 {
            return Err(crate::StorageError::ConfigError(
                "au moins une connexion est nécessaire".to_string(),
            ));
        }
        Ok(())
    }
}

/// Gestionnaire de la connexion : il possède le pool.
pub struct DatabaseManager {
    config: DatabaseConfig,
    pool: Option<Arc<DatabasePool>>,
}

/// Adresse comprise par sqlx pour une base SQLite. sqlx exige une URL `sqlite://`.
fn sqlite_url(connection: &str) -> String {
    if connection.starts_with("sqlite:") {
        connection.to_string()
    } else if is_memory_database(connection) {
        "sqlite::memory:".to_string()
    } else {
        format!("sqlite://{connection}")
    }
}

/// Vrai pour les deux notations d'une base en mémoire.
fn is_memory_database(connection: &str) -> bool {
    matches!(connection, ":memory:" | "sqlite::memory:")
}

impl DatabaseManager {
    /// Prépare un gestionnaire, sans se connecter.
    pub fn new(config: DatabaseConfig) -> Self {
        Self { config, pool: None }
    }

    /// Paramètres du gestionnaire.
    pub fn config(&self) -> &DatabaseConfig {
        &self.config
    }

    /// Une part du pool, à donner aux dépôts et aux gestionnaires de requêtes.
    pub fn shared_pool(&self) -> crate::Result<Arc<DatabasePool>> {
        Ok(Arc::clone(self.pool()?))
    }

    /// Se connecte.
    pub async fn connect(&mut self) -> crate::Result<()> {
        self.config.validate()?;
        let pool = match self.config.db_type {
            DatabaseType::Sqlite => DatabasePool::Sqlite({
                let connection = self.config.connection_string.as_str();
                let is_memory = is_memory_database(connection);
                let options = SqliteConnectOptions::from_str(&sqlite_url(connection))?
                    .create_if_missing(true)
                    .journal_mode(sqlx::sqlite::SqliteJournalMode::Wal)
                    .synchronous(sqlx::sqlite::SqliteSynchronous::Normal)
                    // SQLite n'admet qu'un rédacteur à la fois : deux tâches qui archivent de
                    // front, une suppression pendant une écriture. Le second attend, au lieu
                    // d'échouer — et l'archivage d'une grosse archive prend plus de cinq secondes,
                    // le délai par défaut.
                    .busy_timeout(BUSY_TIMEOUT);
                // Une base en mémoire est privée à chaque connexion : le pool est limité à
                // une, pour que toutes les requêtes voient les mêmes données. sqlx ne crée
                // pas le fichier sans `create_if_missing`.
                SqlitePoolOptions::new()
                    .max_connections(if is_memory {
                        1
                    } else {
                        self.config.max_connections
                    })
                    .acquire_timeout(Duration::from_secs(10))
                    .connect_with(options)
                    .await?
            }),
            DatabaseType::Postgres => DatabasePool::Postgres(
                PgPoolOptions::new()
                    .max_connections(self.config.max_connections)
                    .acquire_timeout(Duration::from_secs(10))
                    .connect(&self.config.connection_string)
                    .await?,
            ),
        };
        self.pool = Some(Arc::new(pool));
        info!("Connexion établie");
        Ok(())
    }

    /// Se connecte et applique les migrations.
    pub async fn initialize(&mut self) -> crate::Result<()> {
        self.connect().await?;
        self.migrate().await
    }

    /// Applique les migrations.
    pub async fn migrate(&self) -> crate::Result<()> {
        match self.pool()?.as_ref() {
            DatabasePool::Sqlite(pool) => {
                sqlx::migrate!("./migrations/sqlite").run(pool).await?;
            }
            DatabasePool::Postgres(pool) => {
                sqlx::migrate!("./migrations/postgres").run(pool).await?;
            }
        }
        info!("Migrations appliquées");
        Ok(())
    }

    /// Le pool, si la connexion est établie.
    pub fn pool(&self) -> crate::Result<&Arc<DatabasePool>> {
        self.pool.as_ref().ok_or_else(|| {
            crate::StorageError::ConnectionError("base de données non connectée".to_string())
        })
    }

    /// Vérifie que la base répond.
    pub async fn health_check(&self) -> crate::Result<()> {
        self.pool()?.execute("SELECT 1", &[]).await?;
        Ok(())
    }
}

/// Pool de connexions, pour l'un ou l'autre des deux bases.
#[derive(Clone)]
pub enum DatabasePool {
    Sqlite(Pool<Sqlite>),
    Postgres(Pool<Postgres>),
}

/// Exécute le même code sur l'un ou l'autre des pools. `executor` désigne, dans `body`, une
/// référence au pool (`&Pool<Sqlite>` ou `&Pool<Postgres>`) : `body` est compilé deux fois.
macro_rules! on_pool {
    ($pool:expr, $executor:ident => $body:expr) => {
        match $pool {
            DatabasePool::Sqlite(pool) => {
                let $executor = pool;
                $body
            }
            DatabasePool::Postgres(pool) => {
                let $executor = pool;
                $body
            }
        }
    };
}

pub(crate) use on_pool;

/// Une valeur passée à une requête. Dates et identifiants universels sont au format texte, lu
/// pareil par les deux bases ; les nombres sont des entiers 64 bits, car PostgreSQL refuse de
/// comparer un `bigint` à un texte.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Argument {
    Text(String),
    Int(i64),
}

impl From<String> for Argument {
    fn from(text: String) -> Self {
        Argument::Text(text)
    }
}

impl From<&str> for Argument {
    fn from(text: &str) -> Self {
        Argument::Text(text.to_string())
    }
}

impl From<i64> for Argument {
    fn from(value: i64) -> Self {
        Argument::Int(value)
    }
}

/// Lie les arguments à la requête. Le texte est lié par emprunt : les chaînes d'un lot ne sont
/// pas recopiées une deuxième fois.
fn bind<'q, DB: sqlx::Database>(
    sql: impl sqlx::SqlSafeStr,
    arguments: &'q [Argument],
) -> sqlx::query::Query<'q, DB, <DB as sqlx::Database>::Arguments>
where
    &'q str: sqlx::Encode<'q, DB> + sqlx::Type<DB>,
    i64: sqlx::Encode<'q, DB> + sqlx::Type<DB>,
{
    let mut query = sqlx::query(sql);
    for argument in arguments {
        query = match argument {
            Argument::Text(text) => query.bind(text.as_str()),
            Argument::Int(value) => query.bind(*value),
        };
    }
    query
}

/// Nombre de lignes touchées, lu pareil sur les deux bases.
pub(crate) trait RowsAffected {
    fn affected(&self) -> u64;
}

impl RowsAffected for sqlx::sqlite::SqliteQueryResult {
    fn affected(&self) -> u64 {
        self.rows_affected()
    }
}

impl RowsAffected for sqlx::postgres::PgQueryResult {
    fn affected(&self) -> u64 {
        self.rows_affected()
    }
}

/// Exécute une requête qui ne rend rien ; retourne le nombre de lignes touchées.
pub(crate) async fn execute<'a, DB>(
    executor: impl sqlx::Executor<'a, Database = DB>,
    sql: impl sqlx::SqlSafeStr,
    arguments: &'a [Argument],
) -> crate::Result<u64>
where
    DB: sqlx::Database,
    &'a str: sqlx::Encode<'a, DB> + sqlx::Type<DB>,
    i64: sqlx::Encode<'a, DB> + sqlx::Type<DB>,
    <DB as sqlx::Database>::Arguments: sqlx::IntoArguments<DB>,
    <DB as sqlx::Database>::QueryResult: RowsAffected,
{
    Ok(bind::<DB>(sql, arguments)
        .execute(executor)
        .await?
        .affected())
}

/// Lit des lignes et les convertit.
///
/// `convert` reçoit chaque ligne par le trait `sqlx::Row` : les colonnes se lisent par leur nom.
pub(crate) async fn fetch<'a, DB, T>(
    executor: impl sqlx::Executor<'a, Database = DB>,
    sql: impl sqlx::SqlSafeStr,
    arguments: &'a [Argument],
    convert: impl for<'r> Fn(&'r <DB as sqlx::Database>::Row) -> crate::Result<T>,
) -> crate::Result<Vec<T>>
where
    DB: sqlx::Database,
    &'a str: sqlx::Encode<'a, DB> + sqlx::Type<DB>,
    i64: sqlx::Encode<'a, DB> + sqlx::Type<DB>,
    <DB as sqlx::Database>::Arguments: sqlx::IntoArguments<DB>,
{
    let rows: Vec<<DB as sqlx::Database>::Row> =
        bind::<DB>(sql, arguments).fetch_all(executor).await?;
    rows.iter().map(convert).collect()
}

/// Une ligne de `sequences` à insérer : l'oligo, et son rang dans l'archive.
pub struct SequenceRow<'a> {
    pub sequence: &'a str,
    pub position: usize,
}

/// Contenu de la colonne `metadata`, héritée du format 0.1 : les mêmes informations que les
/// colonnes `archive` et `position`, en JSON.
#[derive(serde::Serialize)]
struct Metadata<'a> {
    archive: &'a str,
    position: usize,
}

/// Ce qu'un lot d'insertion garde pour le suivant. Après le premier lot, plus rien n'est alloué.
#[derive(Default)]
pub struct SequenceBuffers {
    uuids: Vec<String>,
    metadata: Vec<Vec<u8>>,
}

/// Écrit les lignes d'une archive d'une seule requête : un identifiant et une date pour chacune.
/// Les identifiants et les métadonnées sont composés dans les tampons de `buffers`.
async fn insert_sequences<'e, 'a, DB>(
    executor: impl sqlx::Executor<'e, Database = DB>,
    archive: &'a str,
    now: &'a str,
    rows: &'a [SequenceRow<'a>],
    buffers: &'a mut SequenceBuffers,
) -> crate::Result<u64>
where
    'a: 'e,
    DB: sqlx::Database,
    &'a str: sqlx::Encode<'a, DB> + sqlx::Type<DB>,
    i64: sqlx::Encode<'a, DB> + sqlx::Type<DB>,
    <DB as sqlx::Database>::Arguments: sqlx::IntoArguments<DB>,
    <DB as sqlx::Database>::QueryResult: RowsAffected,
{
    // `$1`…`$7` pour la première ligne, `$8`…`$14` pour la suivante, et ainsi de suite.
    let mut sql = String::with_capacity(76 * rows.len() + 130);
    sql.push_str(
        "INSERT INTO sequences \
         (uuid, sequence_data, metadata, created_at, updated_at, archive, position) VALUES ",
    );
    for rank in 0..rows.len() {
        if rank > 0 {
            sql.push_str(", ");
        }
        let first = 7 * rank + 1;
        write!(
            sql,
            "(${first}, ${}, ${}, ${}, ${}, ${}, ${})",
            first + 1,
            first + 2,
            first + 3,
            first + 4,
            first + 5,
            first + 6
        )
        .expect("écrire dans une chaîne en mémoire");
    }

    // Les tampons d'abord, les emprunts ensuite : la requête les garde jusqu'à son exécution.
    buffers.uuids.resize_with(rows.len(), String::new);
    buffers.metadata.resize_with(rows.len(), Vec::new);
    for ((row, uuid), metadata) in rows
        .iter()
        .zip(&mut buffers.uuids)
        .zip(&mut buffers.metadata)
    {
        let fresh = Uuid::new_v4();
        uuid.clear();
        uuid.push_str(fresh.as_hyphenated().encode_lower(&mut [0u8; 36]));
        metadata.clear();
        serde_json::to_writer(
            metadata,
            &Metadata {
                archive,
                position: row.position,
            },
        )
        .map_err(|e| StorageError::DatabaseError(e.to_string()))?;
    }

    // Une requête construite à la main : elle est sûre, ses seuls paramètres sont liés.
    let mut query = sqlx::query(sqlx::AssertSqlSafe(sql));
    for ((row, uuid), metadata) in rows.iter().zip(&buffers.uuids).zip(&buffers.metadata) {
        // Le JSON que serde écrit est de l'UTF-8.
        let metadata = std::str::from_utf8(metadata).expect("du JSON est de l'UTF-8");
        query = query
            .bind(uuid.as_str())
            .bind(row.sequence)
            .bind(metadata)
            .bind(now)
            .bind(now)
            .bind(archive)
            .bind(row.position as i64);
    }
    Ok(query.execute(executor).await?.affected())
}

impl DatabasePool {
    /// Exécute une requête autonome ; retourne le nombre de lignes touchées. Une requête
    /// construite à la main passe par [`sqlx::AssertSqlSafe`].
    pub async fn execute(
        &self,
        sql: impl sqlx::SqlSafeStr,
        arguments: &[Argument],
    ) -> crate::Result<u64> {
        on_pool!(self, executor => execute(executor, sql, arguments).await)
    }

    /// Vérifie que la base répond, sans rien lire d'autre.
    pub async fn ping(&self) -> crate::Result<()> {
        on_pool!(self, executor => {
            sqlx::query("SELECT 1").execute(executor).await?;
            Ok(())
        })
    }

    /// Ouvre une transaction.
    pub async fn begin(&self) -> crate::Result<Transaction<'_>> {
        Ok(match self {
            DatabasePool::Sqlite(pool) => Transaction::Sqlite(pool.begin().await?),
            DatabasePool::Postgres(pool) => Transaction::Postgres(pool.begin().await?),
        })
    }
}

/// Transaction en cours.
pub enum Transaction<'a> {
    Sqlite(sqlx::Transaction<'a, Sqlite>),
    Postgres(sqlx::Transaction<'a, Postgres>),
}

impl Transaction<'_> {
    /// Exécute une requête dans la transaction.
    pub async fn execute(
        &mut self,
        sql: impl sqlx::SqlSafeStr,
        arguments: &[Argument],
    ) -> crate::Result<u64> {
        match self {
            Transaction::Sqlite(transaction) => execute(&mut **transaction, sql, arguments).await,
            Transaction::Postgres(transaction) => execute(&mut **transaction, sql, arguments).await,
        }
    }

    /// Lignes d'oligos par requête d'insertion, selon la base.
    pub fn batch_size(&self) -> usize {
        match self {
            Transaction::Sqlite(_) => BATCH_SIZE,
            Transaction::Postgres(_) => POSTGRES_BATCH_SIZE,
        }
    }

    /// Écrit des lignes de `sequences` pour l'archive `archive`, datées de `now` ([`SequenceRow`]).
    pub async fn insert_sequences<'a>(
        &mut self,
        archive: &'a str,
        now: &'a str,
        rows: &'a [SequenceRow<'a>],
        buffers: &'a mut SequenceBuffers,
    ) -> crate::Result<u64> {
        match self {
            Transaction::Sqlite(transaction) => {
                insert_sequences(&mut **transaction, archive, now, rows, buffers).await
            }
            Transaction::Postgres(transaction) => {
                insert_sequences(&mut **transaction, archive, now, rows, buffers).await
            }
        }
    }

    /// Valide la transaction. Un abandon implicite (drop) annule ce qui a été fait.
    pub async fn commit(self) -> crate::Result<()> {
        match self {
            Transaction::Sqlite(transaction) => transaction.commit().await?,
            Transaction::Postgres(transaction) => transaction.commit().await?,
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sqlite_urls() {
        assert_eq!(sqlite_url(":memory:"), "sqlite::memory:");
        assert_eq!(sqlite_url("sqlite::memory:"), "sqlite::memory:");
        assert_eq!(sqlite_url("base.db"), "sqlite://base.db");
        assert_eq!(sqlite_url("sqlite://base.db"), "sqlite://base.db");
        assert_eq!(sqlite_url("data/base.db"), "sqlite://data/base.db");
    }

    #[test]
    fn configuration_is_checked() {
        assert!(DatabaseConfig::sqlite("base.db").validate().is_ok());
        assert!(DatabaseConfig::postgres("postgres://h/base")
            .validate()
            .is_ok());
        assert!(DatabaseConfig::sqlite("  ").validate().is_err());
        let mut config = DatabaseConfig::sqlite("base.db");
        config.max_connections = 0;
        assert!(config.validate().is_err());
    }

    #[test]
    fn a_manager_without_connection_reports_it() {
        let manager = DatabaseManager::new(DatabaseConfig::sqlite(":memory:"));
        assert!(manager.pool().is_err());
        assert!(manager.shared_pool().is_err());
    }
}
