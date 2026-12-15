use super::*;

impl<'a> IntegrationManager<'a> {
    pub fn upsert_registry_entries(
        &self,
        entries: &[RegistryEntry],
    ) -> Result<(), IntegrationError> {
        if entries.is_empty() {
            return Ok(());
        }

        let cached_at = Utc::now().to_rfc3339();
        let tx = self.conn.unchecked_transaction().map_err(|e| {
            IntegrationError::Other(format!("Failed to start mcp_registry transaction: {}", e))
        })?;

        let mut rows_written = 0usize;
        {
            let mut stmt = tx
                .prepare(
                    r#"INSERT INTO mcp_registry
                       (name, title, description, version, icon_url, website_url, repository_url,
                        packages_json, remotes_json, categories, keywords, author,
                        published_at, updated_at, cached_at)
                       VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)
                       ON CONFLICT(name) DO UPDATE SET
                           title = excluded.title,
                           description = excluded.description,
                           version = excluded.version,
                           icon_url = excluded.icon_url,
                           website_url = excluded.website_url,
                           repository_url = excluded.repository_url,
                           packages_json = excluded.packages_json,
                           remotes_json = excluded.remotes_json,
                           categories = excluded.categories,
                           keywords = excluded.keywords,
                           author = excluded.author,
                           published_at = excluded.published_at,
                           updated_at = excluded.updated_at,
                           cached_at = excluded.cached_at
                       WHERE
                           mcp_registry.title IS NOT excluded.title OR
                           mcp_registry.description IS NOT excluded.description OR
                           mcp_registry.version IS NOT excluded.version OR
                           mcp_registry.icon_url IS NOT excluded.icon_url OR
                           mcp_registry.website_url IS NOT excluded.website_url OR
                           mcp_registry.repository_url IS NOT excluded.repository_url OR
                           mcp_registry.packages_json IS NOT excluded.packages_json OR
                           mcp_registry.remotes_json IS NOT excluded.remotes_json OR
                           mcp_registry.categories IS NOT excluded.categories OR
                           mcp_registry.keywords IS NOT excluded.keywords OR
                           mcp_registry.author IS NOT excluded.author OR
                           mcp_registry.published_at IS NOT excluded.published_at OR
                           mcp_registry.updated_at IS NOT excluded.updated_at"#,
                )
                .map_err(|e| {
                    IntegrationError::Other(format!("Failed to prepare mcp_registry upsert: {}", e))
                })?;

            for entry in entries {
                rows_written += stmt
                    .execute(params![
                        &entry.name,
                        &entry.title,
                        &entry.description,
                        &entry.version,
                        &entry.icon_url,
                        &entry.website_url,
                        &entry.repository_url,
                        &entry.packages_json,
                        &entry.remotes_json,
                        &entry.categories,
                        &entry.keywords,
                        &entry.author,
                        &entry.published_at,
                        &entry.updated_at,
                        &cached_at,
                    ])
                    .map_err(|e| {
                        IntegrationError::Other(format!(
                            "Failed to upsert mcp_registry entry: {}",
                            e
                        ))
                    })?;
            }
        }

        // Preserve cache-freshness tracking via MAX(cached_at) without
        // rewriting unchanged rows into the WAL.
        if rows_written == 0 {
            if let Some(last_entry) = entries.last() {
                tx.execute(
                    "UPDATE mcp_registry SET cached_at = ?1 WHERE name = ?2",
                    params![&cached_at, &last_entry.name],
                )
                .map_err(|e| {
                    IntegrationError::Other(format!(
                        "Failed to touch mcp_registry freshness timestamp: {}",
                        e
                    ))
                })?;
            }
        }

        tx.commit().map_err(|e| {
            IntegrationError::Other(format!("Failed to commit mcp_registry upsert: {}", e))
        })?;

        Ok(())
    }

    /// Search cached MCP registry entries with optional query/category filters.
    pub fn get_registry_entries(
        &self,
        query: Option<&str>,
        category: Option<&str>,
        sort: Option<&str>,
        limit: u32,
        offset: u32,
    ) -> Result<Vec<RegistryEntry>, IntegrationError> {
        let limit = if limit == 0 { 50 } else { limit } as i64;
        let offset = offset as i64;
        let query = normalize_filter(query);
        let category = normalize_filter(category);
        let sort = RegistrySort::from_str(sort.unwrap_or("name"));
        let sql = format!(
            r#"SELECT name, title, description, version, icon_url, website_url, repository_url,
                      packages_json, remotes_json, categories, keywords, author,
                      published_at, updated_at, cached_at
               FROM mcp_registry
               WHERE
                    (?1 IS NULL OR
                        LOWER(name) LIKE '%' || LOWER(?1) || '%' OR
                        LOWER(COALESCE(title, '')) LIKE '%' || LOWER(?1) || '%' OR
                        LOWER(COALESCE(description, '')) LIKE '%' || LOWER(?1) || '%' OR
                        LOWER(COALESCE(keywords, '')) LIKE '%' || LOWER(?1) || '%')
                 AND (?2 IS NULL OR LOWER(COALESCE(categories, '')) LIKE '%' || LOWER(?2) || '%')
               ORDER BY {}
               LIMIT ?3 OFFSET ?4"#,
            sort.order_by_sql()
        );

        let mut stmt = self
            .conn
            .prepare(&sql)
            .map_err(|e| IntegrationError::Other(format!("Query error: {}", e)))?;

        let rows = stmt
            .query_map(params![query, category, limit, offset], |row| {
                Ok(row_to_registry_entry(row))
            })
            .map_err(|e| IntegrationError::Other(format!("Query error: {}", e)))?;

        let mut entries = Vec::new();
        for row in rows {
            entries.push(row.map_err(|e| IntegrationError::Other(format!("Row error: {}", e)))?);
        }
        Ok(entries)
    }

    /// Get a single cached MCP registry entry by primary key.
    pub fn get_registry_entry(
        &self,
        name: &str,
    ) -> Result<Option<RegistryEntry>, IntegrationError> {
        self.conn
            .query_row(
                r#"SELECT name, title, description, version, icon_url, website_url, repository_url,
                          packages_json, remotes_json, categories, keywords, author,
                          published_at, updated_at, cached_at
                   FROM mcp_registry
                   WHERE name = ?"#,
                params![name],
                |row| Ok(row_to_registry_entry(row)),
            )
            .optional()
            .map_err(|e| IntegrationError::Other(format!("Query error: {}", e)))
    }

    /// Get all distinct registry categories.
    pub fn get_registry_categories(&self) -> Result<Vec<String>, IntegrationError> {
        let mut stmt = self
            .conn
            .prepare("SELECT categories FROM mcp_registry WHERE categories IS NOT NULL")
            .map_err(|e| IntegrationError::Other(format!("Query error: {}", e)))?;

        let rows = stmt
            .query_map([], |row| row.get::<_, Option<String>>(0))
            .map_err(|e| IntegrationError::Other(format!("Query error: {}", e)))?;

        let mut categories = BTreeSet::new();
        for row in rows {
            let Some(raw) =
                row.map_err(|e| IntegrationError::Other(format!("Row error: {}", e)))?
            else {
                continue;
            };
            for part in raw.split(',') {
                let value = part.trim();
                if !value.is_empty() {
                    categories.insert(value.to_string());
                }
            }
        }

        Ok(categories.into_iter().collect())
    }

    /// Get total number of cached MCP registry entries.
    pub fn get_registry_count(&self) -> Result<u32, IntegrationError> {
        let count: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM mcp_registry", [], |row| row.get(0))
            .map_err(|e| IntegrationError::Other(format!("Query error: {}", e)))?;

        u32::try_from(count).map_err(|_| {
            IntegrationError::Other(format!(
                "Registry count {} cannot be represented as u32",
                count
            ))
        })
    }

    pub fn get_registry_last_cached_at(&self) -> Result<Option<String>, IntegrationError> {
        self.conn
            .query_row("SELECT MAX(cached_at) FROM mcp_registry", [], |row| {
                row.get(0)
            })
            .map_err(|e| IntegrationError::Other(format!("Query error: {}", e)))
    }
}

#[derive(Debug, Clone, Copy)]
enum RegistrySort {
    Name,
    Updated,
    Published,
}

impl RegistrySort {
    fn from_str(value: &str) -> Self {
        let normalized = value.trim();
        if normalized.eq_ignore_ascii_case("updated") {
            Self::Updated
        } else if normalized.eq_ignore_ascii_case("published") {
            Self::Published
        } else {
            Self::Name
        }
    }

    fn order_by_sql(self) -> &'static str {
        match self {
            Self::Name => "LOWER(COALESCE(NULLIF(title, ''), name)) ASC, LOWER(name) ASC",
            Self::Updated => {
                "COALESCE(NULLIF(updated_at, ''), '0000-00-00T00:00:00Z') DESC, \
                 LOWER(COALESCE(NULLIF(title, ''), name)) ASC, LOWER(name) ASC"
            }
            Self::Published => {
                "COALESCE(NULLIF(published_at, ''), '0000-00-00T00:00:00Z') DESC, \
                 LOWER(COALESCE(NULLIF(title, ''), name)) ASC, LOWER(name) ASC"
            }
        }
    }
}

fn row_to_registry_entry(row: &rusqlite::Row) -> RegistryEntry {
    let icon_url: Option<String> = row.get(4).ok();
    let repository_url: Option<String> = row.get(6).ok();
    let icon_url = resolve_registry_icon_url(icon_url, repository_url.as_deref());

    RegistryEntry {
        name: row.get(0).unwrap_or_default(),
        title: row.get(1).ok(),
        description: row.get(2).ok(),
        version: row.get(3).ok(),
        icon_url,
        website_url: row.get(5).ok(),
        repository_url,
        packages_json: row.get(7).ok(),
        remotes_json: row.get(8).ok(),
        categories: row.get(9).ok(),
        keywords: row.get(10).ok(),
        author: row.get(11).ok(),
        published_at: row.get(12).ok(),
        updated_at: row.get(13).ok(),
        cached_at: row.get(14).unwrap_or_default(),
    }
}

fn resolve_registry_icon_url(
    icon_url: Option<String>,
    repository_url: Option<&str>,
) -> Option<String> {
    if icon_url
        .as_deref()
        .is_some_and(|url| !url.trim().is_empty())
    {
        return icon_url;
    }

    parse_github_owner_from_repository_url(repository_url?)
        .map(|owner| format!("https://github.com/{}.png", owner))
}

fn parse_github_owner_from_repository_url(repository_url: &str) -> Option<String> {
    let trimmed = repository_url.trim();
    if trimmed.is_empty() {
        return None;
    }

    let parsed_url = Url::parse(trimmed)
        .or_else(|_| Url::parse(&format!("https://{}", trimmed)))
        .ok()?;

    let host = parsed_url.host_str()?.to_ascii_lowercase();
    if host != "github.com" && host != "www.github.com" {
        return None;
    }

    let mut path_segments = parsed_url
        .path_segments()?
        .filter(|segment| !segment.is_empty());
    let owner = path_segments.next()?.trim();
    let repo = path_segments.next()?.trim();

    if owner.is_empty() || repo.is_empty() {
        return None;
    }

    Some(owner.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_entry(index: usize) -> RegistryEntry {
        RegistryEntry {
            name: format!("io.example/server-{index:03}"),
            title: Some(format!("Server {index}")),
            description: Some(format!("Description {index}")),
            version: Some("1.0.0".to_string()),
            icon_url: None,
            website_url: Some(format!("https://example.com/{index}")),
            repository_url: None,
            packages_json: Some("[]".to_string()),
            remotes_json: Some("[]".to_string()),
            categories: Some("developer".to_string()),
            keywords: Some("mcp".to_string()),
            author: Some("Example".to_string()),
            published_at: Some("2026-01-01T00:00:00Z".to_string()),
            updated_at: Some("2026-01-02T00:00:00Z".to_string()),
            cached_at: String::new(),
        }
    }

    fn setup_registry_db() -> Connection {
        let conn = Connection::open_in_memory().expect("open in-memory db");
        schema::init_registry_schema(&conn).expect("init registry schema");
        conn
    }

    #[test]
    fn upsert_registry_entries_empty_slice_is_noop() {
        let conn = setup_registry_db();
        let manager = IntegrationManager::new(&conn);
        let before = conn.total_changes();
        manager
            .upsert_registry_entries(&[])
            .expect("empty upsert succeeds");
        assert_eq!(conn.total_changes(), before);
        assert_eq!(manager.get_registry_count().expect("count"), 0);
        assert_eq!(
            manager.get_registry_last_cached_at().expect("cached_at"),
            None
        );
    }

    #[test]
    fn upsert_registry_entries_skips_unchanged_rows_and_advances_freshness() {
        let conn = setup_registry_db();
        let manager = IntegrationManager::new(&conn);
        let entries: Vec<RegistryEntry> = (0..50).map(sample_entry).collect();

        let before_insert = conn.total_changes();
        manager
            .upsert_registry_entries(&entries)
            .expect("initial upsert succeeds");
        assert_eq!(conn.total_changes() - before_insert, 50);

        let stale_ts = "2026-01-01T00:00:00Z";
        conn.execute("UPDATE mcp_registry SET cached_at = ?1", params![stale_ts])
            .expect("backdate cached_at");

        let before_refresh = conn.total_changes();
        manager
            .upsert_registry_entries(&entries)
            .expect("unchanged refresh succeeds");
        // Only the single freshness touch should write a row.
        assert_eq!(conn.total_changes() - before_refresh, 1);

        let last_cached = manager
            .get_registry_last_cached_at()
            .expect("last cached_at")
            .expect("non-empty cached_at");
        assert!(last_cached.as_str() > stale_ts);

        let untouched_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM mcp_registry WHERE cached_at = ?1",
                params![stale_ts],
                |row| row.get(0),
            )
            .expect("count untouched rows");
        assert_eq!(untouched_count, 49);
    }

    #[test]
    fn upsert_registry_entries_updates_only_changed_rows_including_null_transitions() {
        let conn = setup_registry_db();
        let manager = IntegrationManager::new(&conn);
        let mut entries: Vec<RegistryEntry> = (0..20).map(sample_entry).collect();

        manager
            .upsert_registry_entries(&entries)
            .expect("initial upsert succeeds");

        let stale_ts = "2026-01-01T00:00:00Z";
        conn.execute("UPDATE mcp_registry SET cached_at = ?1", params![stale_ts])
            .expect("backdate cached_at");

        // Modify two rows: one Some -> Some, one None -> Some.
        entries[3].version = Some("1.1.0".to_string());
        entries[7].icon_url = Some("https://example.com/icon.png".to_string());

        let before_update = conn.total_changes();
        manager
            .upsert_registry_entries(&entries)
            .expect("partial update succeeds");
        assert_eq!(conn.total_changes() - before_update, 2);

        let updated_three = manager
            .get_registry_entry(&entries[3].name)
            .expect("get entry 3")
            .expect("entry 3 exists");
        assert_eq!(updated_three.version.as_deref(), Some("1.1.0"));
        assert!(updated_three.cached_at.as_str() > stale_ts);

        let untouched_zero = manager
            .get_registry_entry(&entries[0].name)
            .expect("get entry 0")
            .expect("entry 0 exists");
        assert_eq!(untouched_zero.cached_at, stale_ts);

        // Verify Some -> None transition is also detected by IS NOT.
        entries[7].icon_url = None;
        let before_clear = conn.total_changes();
        manager
            .upsert_registry_entries(&entries)
            .expect("clear field succeeds");
        assert_eq!(conn.total_changes() - before_clear, 1);

        let cleared_seven = manager
            .get_registry_entry(&entries[7].name)
            .expect("get entry 7")
            .expect("entry 7 exists");
        assert_eq!(cleared_seven.icon_url, None);
    }
}
