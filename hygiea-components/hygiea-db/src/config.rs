//! 连接池配置的公共部分：连哪个库（每种数据库一个）和池怎么管（所有数据库、框架共用）。
//! 各连接池的配置由它们拼起来，配置文件里是 `[db.connect]`、`[db.pool]` 两段

#[cfg(any(feature = "sqlx", feature = "seaorm"))]
use std::time::Duration;

use serde::Deserialize;

#[cfg(any(feature = "postgres", feature = "mysql"))]
use hygiea_core::app::RegistryConfig;

#[cfg(any(feature = "postgres", feature = "mysql", sqlx_sqlite))]
use hygiea_core::Result;

// ---- PostgreSQL -------------------------------------------------------------

/// 连哪个 PostgreSQL 库，sqlx、SeaORM 的连接池共用
#[cfg(feature = "postgres")]
#[derive(Clone, Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PgConnectConfig {
    pub scheme: String,
    pub host: String,
    pub port: u16,
    pub username: String,
    pub password: String,
    pub database: String,
    /// 连接 URL 的参数，不带开头的 `?`，比如 `sslmode=require`
    pub params: String,
    /// search_path，多个用逗号分隔；空的用数据库默认的。用连接的启动参数传：经 PgBouncer transaction 模式时，
    /// PgBouncer 要在 `track_extra_parameters` 里带上 `search_path`，否则连不上（`unsupported startup parameter`）
    pub schema_search_path: String,
}

#[cfg(feature = "postgres")]
impl Default for PgConnectConfig {
    fn default() -> Self {
        Self {
            scheme: "postgres".to_string(),
            host: "localhost".to_string(),
            port: 5432,
            username: "postgres".to_string(),
            password: "postgres".to_string(),
            database: "postgres".to_string(),
            params: String::new(),
            schema_search_path: String::new(),
        }
    }
}

#[cfg(feature = "postgres")]
impl PgConnectConfig {
    /// 连接 URL，不带 search_path（各框架另外设）。连接的 `application_name` 统一用 [`RegistryConfig::app_name`]
    /// （空的不设），`params` 里不能自己写，写了报 `AppErr::InvalidConfig`
    pub fn url(&self, registry_config: &RegistryConfig) -> Result<String> {
        use hygiea_core::app::AppErr;
        use hygiea_core::err;

        let mut params = self.params.trim_start_matches('?').to_string();
        let has_name = params
            .split('&')
            .any(|pair| pair.split('=').next() == Some("application_name"));
        if has_name {
            return Err(err!(
                AppErr::InvalidConfig,
                "connect.params: application_name comes from [registry] app_name, don't set it here"
            ));
        }
        let app_name = &registry_config.app_name;
        if !app_name.is_empty() {
            if !params.is_empty() {
                params.push('&');
            }
            params.push_str("application_name=");
            params.push_str(&percent_encode(app_name));
        }
        let query = if params.is_empty() {
            String::new()
        } else {
            format!("?{params}")
        };
        Ok(format!(
            "{}://{}:{}@{}:{}/{}{}",
            self.scheme, self.username, self.password, self.host, self.port, self.database, query
        ))
    }

    /// 日志、错误里用的连接目标，不带密码
    pub(crate) fn target(&self) -> String {
        format!(
            "postgres {}@{}:{}/{}",
            self.username, self.host, self.port, self.database
        )
    }

    /// sqlx 的连接参数，带上 search_path 和 `application_name`（见 [`url`](Self::url)）
    #[cfg(any(feature = "sqlx", sqlx_live_config, sqlx_lock_pg))]
    pub(crate) fn sqlx_options(
        &self,
        registry_config: &RegistryConfig,
    ) -> Result<sqlx::postgres::PgConnectOptions> {
        use hygiea_core::app::AppErr;
        use hygiea_core::{ResultExt, err};

        let options: sqlx::postgres::PgConnectOptions = self
            .url(registry_config)?
            .parse()
            .wrap_err(|| err!(AppErr::InvalidConfig, "invalid postgres connection url"))?;
        Ok(with_search_path(options, &self.schema_search_path))
    }
}

/// search_path 作为连接的启动参数（`-c search_path=..`）原样交给 PG 解析，空的不设、用数据库默认的。
/// sqlx、SeaORM 的连接都经过这里，同一个值两边解析出来一样；经 PgBouncer 时要它的 `track_extra_parameters` 带上 `search_path`
#[cfg(sqlx_pg)]
pub(crate) fn with_search_path(
    options: sqlx::postgres::PgConnectOptions,
    search_path: &str,
) -> sqlx::postgres::PgConnectOptions {
    if search_path.is_empty() {
        options
    } else {
        options.options([("search_path", search_path)])
    }
}

/// 动态配置、锁单独连的库（`[db.live_config.connect]`、`[db.lock.connect]`）：每项都可以不写，不写的沿用
/// `[db.connect]`，只写不一样的（比如换个用户、schema）。只有 `uses` 带 1（有业务池）时能写，没有业务池时直接写在 `[db.connect]` 里
#[cfg(all(feature = "postgres", any(live_config_pg, lock_pg)))]
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PgConnectOverride {
    pub scheme: Option<String>,
    pub host: Option<String>,
    pub port: Option<u16>,
    pub username: Option<String>,
    pub password: Option<String>,
    pub database: Option<String>,
    pub params: Option<String>,
    pub schema_search_path: Option<String>,
}

#[cfg(all(feature = "postgres", any(live_config_pg, lock_pg)))]
impl PgConnectOverride {
    /// 一项都没写
    pub(crate) fn is_empty(&self) -> bool {
        let Self {
            scheme,
            host,
            port,
            username,
            password,
            database,
            params,
            schema_search_path,
        } = self;
        scheme.is_none()
            && host.is_none()
            && port.is_none()
            && username.is_none()
            && password.is_none()
            && database.is_none()
            && params.is_none()
            && schema_search_path.is_none()
    }

    /// 写了的项盖到 `main` 上
    pub(crate) fn merge(&self, main: &PgConnectConfig) -> PgConnectConfig {
        let pick =
            |value: &Option<String>, main: &String| value.clone().unwrap_or_else(|| main.clone());
        PgConnectConfig {
            scheme: pick(&self.scheme, &main.scheme),
            host: pick(&self.host, &main.host),
            port: self.port.unwrap_or(main.port),
            username: pick(&self.username, &main.username),
            password: pick(&self.password, &main.password),
            database: pick(&self.database, &main.database),
            params: pick(&self.params, &main.params),
            schema_search_path: pick(&self.schema_search_path, &main.schema_search_path),
        }
    }
}

/// URL 参数值里的特殊字符转成 `%XX`（应用名正常只有 `[a-z0-9_-]`，不经过 Registry 时可能是别的）
#[cfg(feature = "postgres")]
fn percent_encode(value: &str) -> String {
    value
        .bytes()
        .map(|b| match b {
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

// ---- MySQL ------------------------------------------------------------------

/// 连哪个 MySQL 库，sqlx、SeaORM 的连接池共用
#[cfg(feature = "mysql")]
#[derive(Clone, Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct MySqlConnectConfig {
    pub host: String,
    pub port: u16,
    pub username: String,
    pub password: String,
    pub database: String,
    /// 连接 URL 的参数，不带开头的 `?`，比如 `ssl-mode=required`
    pub params: String,
}

#[cfg(feature = "mysql")]
impl Default for MySqlConnectConfig {
    fn default() -> Self {
        Self {
            host: "localhost".to_string(),
            port: 3306,
            username: "root".to_string(),
            password: String::new(),
            database: "mysql".to_string(),
            params: String::new(),
        }
    }
}

#[cfg(feature = "mysql")]
impl MySqlConnectConfig {
    /// 连接 URL。MySQL 没有 PG 那样的 `application_name`，`registry_config` 现在没用到，签名和 PG 的保持一样
    pub fn url(&self, _registry_config: &RegistryConfig) -> Result<String> {
        let params = self.params.trim_start_matches('?');
        let query = if params.is_empty() {
            String::new()
        } else {
            format!("?{params}")
        };
        Ok(format!(
            "mysql://{}:{}@{}:{}/{}{}",
            self.username, self.password, self.host, self.port, self.database, query
        ))
    }

    /// 日志、错误里用的连接目标，不带密码
    pub(crate) fn target(&self) -> String {
        format!(
            "mysql {}@{}:{}/{}",
            self.username, self.host, self.port, self.database
        )
    }

    /// sqlx 的连接参数（sqlx 的连接池、动态配置的小池、锁单独的池用；只开 SeaORM 时用不到）
    #[cfg(any(feature = "sqlx", live_config_mysql, lock_mysql))]
    pub(crate) fn sqlx_options(
        &self,
        registry_config: &RegistryConfig,
    ) -> Result<sqlx::mysql::MySqlConnectOptions> {
        use hygiea_core::app::AppErr;
        use hygiea_core::{ResultExt, err};

        self.url(registry_config)?
            .parse()
            .wrap_err(|| err!(AppErr::InvalidConfig, "invalid mysql connection url"))
    }
}

/// 动态配置、锁单独连的库（`[db.live_config.connect]`、`[db.lock.connect]`）：每项都可以不写，不写的沿用
/// `[db.connect]`，只写不一样的（比如换个用户、库）。只有 `uses` 带 1（有业务池）时能写，没有业务池时直接写在 `[db.connect]` 里
#[cfg(any(live_config_mysql, lock_mysql))]
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct MySqlConnectOverride {
    pub host: Option<String>,
    pub port: Option<u16>,
    pub username: Option<String>,
    pub password: Option<String>,
    pub database: Option<String>,
    pub params: Option<String>,
}

#[cfg(any(live_config_mysql, lock_mysql))]
impl MySqlConnectOverride {
    /// 一项都没写
    pub(crate) fn is_empty(&self) -> bool {
        let Self {
            host,
            port,
            username,
            password,
            database,
            params,
        } = self;
        host.is_none()
            && port.is_none()
            && username.is_none()
            && password.is_none()
            && database.is_none()
            && params.is_none()
    }

    /// 写了的项盖到 `main` 上
    pub(crate) fn merge(&self, main: &MySqlConnectConfig) -> MySqlConnectConfig {
        let pick =
            |value: &Option<String>, main: &String| value.clone().unwrap_or_else(|| main.clone());
        MySqlConnectConfig {
            host: pick(&self.host, &main.host),
            port: self.port.unwrap_or(main.port),
            username: pick(&self.username, &main.username),
            password: pick(&self.password, &main.password),
            database: pick(&self.database, &main.database),
            params: pick(&self.params, &main.params),
        }
    }
}

// ---- SQLite -----------------------------------------------------------------

/// 连哪个 SQLite 库，以及打开时的设置，sqlx、SeaORM 的连接池共用
#[cfg(sqlx_sqlite)]
#[derive(Clone, Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SqliteConnectConfig {
    /// 文件路径，`:memory:` 是内存库
    pub database: String,
    /// 连接 URL 的参数，不带开头的 `?`
    pub params: String,
    pub create_if_missing: bool,
    pub read_only: bool,
    pub foreign_keys: bool,
    pub shared_cache: bool,
    pub journal_mode: Option<String>,
    pub synchronous: Option<String>,
    #[serde(with = "hygiea_core::datetime::duration_millis::option")]
    pub busy_timeout_millis: Option<Duration>,
    pub statement_cache_capacity: Option<usize>,
}

#[cfg(sqlx_sqlite)]
impl Default for SqliteConnectConfig {
    fn default() -> Self {
        Self {
            database: "hygiea.db".to_string(),
            params: String::new(),
            create_if_missing: true,
            read_only: false,
            foreign_keys: true,
            shared_cache: false,
            journal_mode: Some("wal".to_string()),
            synchronous: Some("full".to_string()),
            busy_timeout_millis: Some(Duration::from_millis(5_000)),
            statement_cache_capacity: Some(100),
        }
    }
}

#[cfg(sqlx_sqlite)]
impl SqliteConnectConfig {
    /// 连接 URL：只有 scheme 和 `params`，不带文件路径（`:memory:` 除外）。
    /// 文件路径由 [`settings`](Self::settings) 按 `Path` 设到连接参数上，不经过 URL 解析，
    /// 所以 Windows 路径、带 `?` `#` `%` 的路径都能原样用
    pub fn url(&self) -> String {
        let base = if self.is_memory() {
            "sqlite::memory:"
        } else {
            "sqlite:"
        };
        let params = self.params.trim_start_matches('?');
        if params.is_empty() {
            base.to_string()
        } else {
            format!("{base}?{params}")
        }
    }

    /// sqlx 的连接参数：URL 加上 [`settings`](Self::settings)（sqlx 的连接池、动态配置的小池用；只开 SeaORM 时用不到）
    #[cfg(any(feature = "sqlx", live_config_sqlite))]
    pub(crate) fn sqlx_options(&self) -> Result<sqlx::sqlite::SqliteConnectOptions> {
        use std::str::FromStr;

        use hygiea_core::app::AppErr;
        use hygiea_core::{ResultExt, err};

        let options = sqlx::sqlite::SqliteConnectOptions::from_str(&self.url()).wrap_err(|| {
            err!(
                AppErr::InvalidConfig,
                format!("invalid SQLite database URL: {}", self.url())
            )
        })?;
        Ok(self.settings()?.apply(options))
    }

    fn is_memory(&self) -> bool {
        self.database == ":memory:"
    }

    /// URL 以外的打开设置（包括文件路径），先解析（写错的在这里报错），再用 [`SqliteSettings::apply`] 加到连接参数上。
    /// SeaORM 只收 URL，要在它建连接参数时用回调加上，回调不能返回错误，所以分成两步
    pub(crate) fn settings(&self) -> Result<SqliteSettings> {
        use std::str::FromStr;

        use hygiea_core::app::AppErr;
        use hygiea_core::{ResultExt, err};

        fn parse<T>(value: &Option<String>, name: &str) -> Result<Option<T>>
        where
            T: FromStr,
            T::Err: std::error::Error + Send + Sync + 'static,
        {
            value
                .as_deref()
                .map(|value| {
                    value.parse().wrap_err(|| {
                        err!(
                            AppErr::InvalidConfig,
                            format!("invalid SQLite {name}: {value}")
                        )
                    })
                })
                .transpose()
        }

        Ok(SqliteSettings {
            filename: (!self.is_memory()).then(|| std::path::PathBuf::from(&self.database)),
            create_if_missing: self.create_if_missing,
            read_only: self.read_only,
            foreign_keys: self.foreign_keys,
            shared_cache: self.shared_cache,
            journal_mode: parse(&self.journal_mode, "journal_mode")?,
            synchronous: parse(&self.synchronous, "synchronous")?,
            busy_timeout: self.busy_timeout_millis,
            statement_cache_capacity: self.statement_cache_capacity,
        })
    }
}

/// 解析好的 SQLite 打开设置，见 [`SqliteConnectConfig::settings`]
#[cfg(sqlx_sqlite)]
#[derive(Clone, Debug)]
pub(crate) struct SqliteSettings {
    /// 数据库文件；内存库是 `None`（文件名由 URL 里的 `:memory:` 决定）
    filename: Option<std::path::PathBuf>,
    create_if_missing: bool,
    read_only: bool,
    foreign_keys: bool,
    shared_cache: bool,
    journal_mode: Option<sqlx::sqlite::SqliteJournalMode>,
    synchronous: Option<sqlx::sqlite::SqliteSynchronous>,
    busy_timeout: Option<Duration>,
    statement_cache_capacity: Option<usize>,
}

#[cfg(sqlx_sqlite)]
impl SqliteSettings {
    pub(crate) fn apply(
        &self,
        options: sqlx::sqlite::SqliteConnectOptions,
    ) -> sqlx::sqlite::SqliteConnectOptions {
        let mut options = options
            .create_if_missing(self.create_if_missing)
            .read_only(self.read_only)
            .foreign_keys(self.foreign_keys)
            .shared_cache(self.shared_cache);
        if let Some(filename) = &self.filename {
            options = options.filename(filename);
        }
        if let Some(value) = self.journal_mode {
            options = options.journal_mode(value);
        }
        if let Some(value) = self.synchronous {
            options = options.synchronous(value);
        }
        if let Some(value) = self.busy_timeout {
            options = options.busy_timeout(value);
        }
        if let Some(value) = self.statement_cache_capacity {
            options = options.statement_cache_capacity(value);
        }
        options
    }
}

/// 动态配置单独连的库（`[db.live_config.connect]`）：每项都可以不写，不写的沿用 `[db.connect]`。只有 `uses` 带 1（有业务池）时能写
#[cfg(live_config_sqlite)]
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SqliteConnectOverride {
    pub database: Option<String>,
    pub params: Option<String>,
    pub create_if_missing: Option<bool>,
    pub read_only: Option<bool>,
    pub foreign_keys: Option<bool>,
    pub shared_cache: Option<bool>,
    pub journal_mode: Option<String>,
    pub synchronous: Option<String>,
    #[serde(with = "hygiea_core::datetime::duration_millis::option")]
    pub busy_timeout_millis: Option<Duration>,
    pub statement_cache_capacity: Option<usize>,
}

#[cfg(live_config_sqlite)]
impl SqliteConnectOverride {
    /// 一项都没写
    pub(crate) fn is_empty(&self) -> bool {
        let Self {
            database,
            params,
            create_if_missing,
            read_only,
            foreign_keys,
            shared_cache,
            journal_mode,
            synchronous,
            busy_timeout_millis,
            statement_cache_capacity,
        } = self;
        database.is_none()
            && params.is_none()
            && create_if_missing.is_none()
            && read_only.is_none()
            && foreign_keys.is_none()
            && shared_cache.is_none()
            && journal_mode.is_none()
            && synchronous.is_none()
            && busy_timeout_millis.is_none()
            && statement_cache_capacity.is_none()
    }

    /// 写了的项盖到 `main` 上
    pub(crate) fn merge(&self, main: &SqliteConnectConfig) -> SqliteConnectConfig {
        SqliteConnectConfig {
            database: self
                .database
                .clone()
                .unwrap_or_else(|| main.database.clone()),
            params: self.params.clone().unwrap_or_else(|| main.params.clone()),
            create_if_missing: self.create_if_missing.unwrap_or(main.create_if_missing),
            read_only: self.read_only.unwrap_or(main.read_only),
            foreign_keys: self.foreign_keys.unwrap_or(main.foreign_keys),
            shared_cache: self.shared_cache.unwrap_or(main.shared_cache),
            journal_mode: self
                .journal_mode
                .clone()
                .or_else(|| main.journal_mode.clone()),
            synchronous: self
                .synchronous
                .clone()
                .or_else(|| main.synchronous.clone()),
            busy_timeout_millis: self.busy_timeout_millis.or(main.busy_timeout_millis),
            statement_cache_capacity: self
                .statement_cache_capacity
                .or(main.statement_cache_capacity),
        }
    }
}

// ---- 连接池 -------------------------------------------------------------------

/// 池怎么管，和数据库、框架无关。数字项不写时按连接池给默认值：
/// 最大连接数 PG、MySQL 10，SQLite 4，最小连接数 PG、MySQL 0，SQLite 1；超时都是 acquire 30 秒、空闲 600 秒、最长存活 1800 秒
#[cfg(any(feature = "sqlx", feature = "seaorm"))]
#[derive(Clone, Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PoolConfig {
    pub max_connections: Option<u32>,
    pub min_connections: Option<u32>,
    /// 从池里拿连接最多等多久
    #[serde(with = "hygiea_core::datetime::duration_secs::option")]
    pub acquire_timeout_secs: Option<Duration>,
    /// 空闲多久的连接关掉
    #[serde(with = "hygiea_core::datetime::duration_secs::option")]
    pub idle_timeout_secs: Option<Duration>,
    /// 连接最长用多久，到了换新的
    #[serde(with = "hygiea_core::datetime::duration_secs::option")]
    pub max_lifetime_secs: Option<Duration>,
    /// 拿连接前先检查还能不能用
    pub test_before_acquire: bool,
    /// 启动时不连，第一次用时才连
    pub connect_lazy: bool,
}

#[cfg(any(feature = "sqlx", feature = "seaorm"))]
impl Default for PoolConfig {
    fn default() -> Self {
        Self {
            max_connections: None,
            min_connections: None,
            acquire_timeout_secs: None,
            idle_timeout_secs: None,
            max_lifetime_secs: None,
            test_before_acquire: true,
            connect_lazy: false,
        }
    }
}

/// 连接池按后端给的默认连接数
#[cfg(any(sqlx_pg, sqlx_sqlite, sqlx_mysql))]
#[derive(Clone, Copy)]
pub(crate) struct PoolSize {
    pub(crate) max: u32,
    pub(crate) min: u32,
}

#[cfg(sqlx_pg)]
pub(crate) const PG_POOL_SIZE: PoolSize = PoolSize { max: 10, min: 0 };
#[cfg(sqlx_mysql)]
pub(crate) const MYSQL_POOL_SIZE: PoolSize = PoolSize { max: 10, min: 0 };
#[cfg(sqlx_sqlite)]
pub(crate) const SQLITE_POOL_SIZE: PoolSize = PoolSize { max: 4, min: 1 };

#[cfg(any(sqlx_pg, sqlx_sqlite, sqlx_mysql))]
impl PoolConfig {
    pub(crate) fn max_connections(&self, size: PoolSize) -> u32 {
        self.max_connections.unwrap_or(size.max)
    }

    pub(crate) fn min_connections(&self, size: PoolSize) -> u32 {
        self.min_connections.unwrap_or(size.min)
    }

    pub(crate) fn acquire_timeout(&self) -> Duration {
        self.acquire_timeout_secs.unwrap_or(Duration::from_secs(30))
    }

    pub(crate) fn idle_timeout(&self) -> Duration {
        self.idle_timeout_secs.unwrap_or(Duration::from_secs(600))
    }

    pub(crate) fn max_lifetime(&self) -> Duration {
        self.max_lifetime_secs.unwrap_or(Duration::from_secs(1800))
    }

    /// sqlx 的池参数
    #[cfg(feature = "sqlx")]
    pub(crate) fn sqlx<DB: sqlx::Database>(&self, size: PoolSize) -> sqlx::pool::PoolOptions<DB> {
        sqlx::pool::PoolOptions::new()
            .max_connections(self.max_connections(size))
            .min_connections(self.min_connections(size))
            .acquire_timeout(self.acquire_timeout())
            .idle_timeout(self.idle_timeout())
            .max_lifetime(self.max_lifetime())
            .test_before_acquire(self.test_before_acquire)
    }
}

/// 测试用：解析 `config/` 下的配置模板（段名是 `db`，写错或多写的配置项解析失败）。
/// 条件和用它的测试（各连接池的 `template_is_code_defaults`）一致：模板里都有 `[db.live_config]` 段，要开 `live-config`；
/// PG、MySQL 的模板还有 `[db.lock]` 段，要再开 `lock`
#[cfg(all(
    test,
    feature = "live-config",
    any(all(feature = "lock", any(sqlx_pg, sqlx_mysql)), sqlx_sqlite)
))]
pub(crate) fn parse_template<T: serde::de::DeserializeOwned>(template: &str) -> T {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Template<T> {
        db: T,
    }
    let parsed: Template<T> = toml::from_str(template).unwrap();
    parsed.db
}

#[cfg(all(test, any(feature = "postgres", feature = "mysql", sqlx_sqlite)))]
mod tests {
    use super::*;

    #[cfg(feature = "mysql")]
    #[test]
    fn mysql_url() {
        let config = MySqlConnectConfig {
            password: "pw".to_string(),
            params: "?ssl-mode=required".to_string(),
            ..Default::default()
        };
        assert_eq!(
            config.url(&RegistryConfig::default()).unwrap(),
            "mysql://root:pw@localhost:3306/mysql?ssl-mode=required"
        );
        assert_eq!(config.target(), "mysql root@localhost:3306/mysql");
    }

    /// 写了的项覆盖，没写的沿用连接池的
    #[cfg(any(live_config_mysql, lock_mysql))]
    #[test]
    fn mysql_override_merges_per_field() {
        let main = MySqlConnectConfig {
            host: "mysql-main".to_string(),
            username: "app".to_string(),
            ..Default::default()
        };
        let merged = MySqlConnectOverride {
            username: Some("app_lock".to_string()),
            database: Some("coord".to_string()),
            ..Default::default()
        }
        .merge(&main);
        assert_eq!(merged.host, "mysql-main");
        assert_eq!(merged.username, "app_lock");
        assert_eq!(merged.database, "coord");
        assert_eq!(merged.port, 3306);
    }

    #[cfg(sqlx_sqlite)]
    #[test]
    fn sqlite_url() {
        assert_eq!(SqliteConnectConfig::default().url(), "sqlite:");
        let memory = SqliteConnectConfig {
            database: ":memory:".to_string(),
            params: "?cache=shared".to_string(),
            ..Default::default()
        };
        assert_eq!(memory.url(), "sqlite::memory:?cache=shared");
        let file = SqliteConnectConfig {
            database: "/var/lib/app/data.db".to_string(),
            params: "mode=ro".to_string(),
            ..Default::default()
        };
        assert_eq!(file.url(), "sqlite:?mode=ro");
    }

    /// 文件路径不经过 URL，原样设到连接参数上：Windows 路径、URL 里有特殊含义的字符都不变
    #[cfg(sqlx_sqlite)]
    #[test]
    fn sqlite_filename_kept_as_is() {
        use std::str::FromStr;

        for database in [r"C:\data\app.db", "/var/lib/a?b#c%20d.db", "hygiea.db"] {
            let config = SqliteConnectConfig {
                database: database.to_string(),
                ..Default::default()
            };
            let base = sqlx::sqlite::SqliteConnectOptions::from_str(&config.url()).unwrap();
            let options = config.settings().unwrap().apply(base);
            assert_eq!(options.get_filename(), std::path::Path::new(database));
        }
    }

    #[cfg(sqlx_sqlite)]
    #[test]
    fn rejects_invalid_sqlite_mode() {
        let config = SqliteConnectConfig {
            journal_mode: Some("not-a-mode".to_string()),
            ..Default::default()
        };
        assert!(config.settings().is_err());
    }

    /// 写了的项覆盖，没写的沿用连接池的
    #[cfg(any(live_config_pg, lock_pg))]
    #[test]
    fn pg_override_merges_per_field() {
        let main = PgConnectConfig {
            host: "pg-main".to_string(),
            username: "app".to_string(),
            schema_search_path: "biz".to_string(),
            ..Default::default()
        };
        let merged = PgConnectOverride {
            username: Some("app_config".to_string()),
            schema_search_path: Some(String::new()),
            ..Default::default()
        }
        .merge(&main);
        assert_eq!(merged.host, "pg-main");
        assert_eq!(merged.username, "app_config");
        assert_eq!(merged.schema_search_path, "", "写成空的也算写了");
        assert_eq!(merged.port, 5432);
    }

    #[cfg(live_config_sqlite)]
    #[test]
    fn sqlite_override_merges_per_field() {
        let main = SqliteConnectConfig {
            database: "main.db".to_string(),
            read_only: true,
            ..Default::default()
        };
        let merged = SqliteConnectOverride {
            database: Some("config.db".to_string()),
            ..Default::default()
        }
        .merge(&main);
        assert_eq!(merged.database, "config.db");
        assert!(merged.read_only);
    }

    /// 只写了一项时，其他项按后端的默认值，不会拿到别的后端的
    #[cfg(any(sqlx_pg, sqlx_sqlite, sqlx_mysql))]
    #[test]
    fn pool_defaults_follow_backend() {
        let config = PoolConfig {
            acquire_timeout_secs: Some(Duration::from_secs(5)),
            ..Default::default()
        };
        let size = PoolSize { max: 4, min: 1 };
        assert_eq!(config.max_connections(size), 4);
        assert_eq!(config.min_connections(size), 1);
        assert_eq!(config.acquire_timeout(), Duration::from_secs(5));
        assert_eq!(config.idle_timeout(), Duration::from_secs(600));
    }
}
