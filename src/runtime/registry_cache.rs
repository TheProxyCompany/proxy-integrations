use super::*;

impl<'a> IntegrationManager<'a> {
    /// Write the entries whose payload differs from the cached row. An
    /// unchanged entry writes nothing, so a refresh with no upstream change
    /// leaves the database file and its WAL untouched. A changed entry takes
    /// the completed-sync mark with it in the same transaction, so a refresh
    /// that stops part way leaves a cache that reads as stale.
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

        let mut changed = 0;
        {
            let mut stmt = tx
                .prepare_cached(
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
                changed += stmt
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
        if changed > 0 {
            tx.execute("DELETE FROM mcp_registry_sync_state WHERE id = 1", [])
                .map_err(|e| {
                    IntegrationError::Other(format!("Failed to clear mcp_registry sync: {}", e))
                })?;
        }

        tx.commit().map_err(|e| {
            IntegrationError::Other(format!("Failed to commit mcp_registry upsert: {}", e))
        })?;

        Ok(())
    }

    /// Record that a whole catalog sync finished. The caller that splits a
    /// sync across several `upsert_registry_entries` calls runs this after the
    /// last one, so an interrupted sync never reads as fresh.
    pub fn mark_registry_sync_completed(&self) -> Result<(), IntegrationError> {
        self.conn
            .execute(
                "INSERT INTO mcp_registry_sync_state (id, synced_at) VALUES (1, ?1)
                 ON CONFLICT(id) DO UPDATE SET synced_at = excluded.synced_at",
                params![Utc::now().to_rfc3339()],
            )
            .map_err(|e| {
                IntegrationError::Other(format!("Failed to mark mcp_registry sync: {}", e))
            })?;
        Ok(())
    }

    /// Whether the cache holds entries from a whole sync that finished less
    /// than `max_age` ago.
    pub fn is_registry_cache_fresh(
        &self,
        max_age: chrono::Duration,
    ) -> Result<bool, IntegrationError> {
        let synced_at: Option<String> = self
            .conn
            .query_row(
                "SELECT synced_at FROM mcp_registry_sync_state
                 WHERE id = 1 AND EXISTS (SELECT 1 FROM mcp_registry)",
                [],
                |row| row.get(0),
            )
            .optional()
            .map_err(|e| IntegrationError::Other(format!("Query error: {}", e)))?;

        Ok(synced_at
            .and_then(|synced_at| DateTime::parse_from_rfc3339(&synced_at).ok())
            .is_some_and(|synced_at| Utc::now().signed_duration_since(synced_at) < max_age))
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

    const DAY: chrono::Duration = chrono::Duration::hours(24);

    fn sample_entry(index: usize) -> RegistryEntry {
        RegistryEntry {
            name: format!("io.example/server-{index:04}"),
            title: Some(format!("Server {index}")),
            description: Some(format!("Description {index}")),
            version: Some("1.0.0".to_string()),
            icon_url: Some("https://example.com/icon.png".to_string()),
            website_url: Some(format!("https://example.com/{index}")),
            repository_url: Some("https://example.com/repository".to_string()),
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

    /// A file-backed WAL database, as proxy.db is, that never checkpoints, so
    /// the WAL file grows by every frame a write commits.
    fn open_registry_db() -> (tempfile::TempDir, Connection) {
        let dir = tempfile::tempdir().expect("create temp dir");
        let conn = Connection::open(dir.path().join("registry.db")).expect("open db");
        conn.pragma_update(None, "journal_mode", "WAL")
            .expect("enable WAL");
        conn.pragma_update(None, "wal_autocheckpoint", 0)
            .expect("disable checkpoints");
        schema::init_registry_schema(&conn).expect("init registry schema");
        (dir, conn)
    }

    fn wal_bytes(dir: &tempfile::TempDir) -> u64 {
        std::fs::metadata(dir.path().join("registry.db-wal"))
            .expect("WAL file")
            .len()
    }

    fn stored_payload(manager: &IntegrationManager, name: &str) -> serde_json::Value {
        payload(
            &manager
                .get_registry_entry(name)
                .expect("read entry")
                .expect("entry exists"),
        )
    }

    fn payload(entry: &RegistryEntry) -> serde_json::Value {
        let mut value = serde_json::to_value(entry).expect("serialize entry");
        value["cached_at"].take();
        value
    }

    fn names(entries: &[RegistryEntry]) -> Vec<&str> {
        entries.iter().map(|entry| entry.name.as_str()).collect()
    }

    #[test]
    fn an_unchanged_refresh_writes_no_row_and_no_wal_frame() {
        let (dir, conn) = open_registry_db();
        let manager = IntegrationManager::new(&conn);
        let entries: Vec<RegistryEntry> = (0..1250).map(sample_entry).collect();

        let empty_wal = wal_bytes(&dir);
        let before_cold = conn.total_changes();
        for chunk in entries.chunks(500) {
            manager.upsert_registry_entries(chunk).expect("cold upsert");
        }
        assert_eq!(conn.total_changes() - before_cold, 1250);
        manager.mark_registry_sync_completed().expect("mark sync");
        let cold_wal = wal_bytes(&dir);
        assert!(cold_wal > empty_wal);

        let before_warm = conn.total_changes();
        for chunk in entries.chunks(500) {
            manager.upsert_registry_entries(chunk).expect("warm upsert");
        }
        manager.upsert_registry_entries(&[]).expect("empty upsert");
        assert_eq!(conn.total_changes(), before_warm);
        assert_eq!(wal_bytes(&dir), cold_wal);
    }

    #[test]
    fn the_cache_is_fresh_only_after_a_whole_sync_is_marked() {
        let (_dir, conn) = open_registry_db();
        let manager = IntegrationManager::new(&conn);
        let mut entries: Vec<RegistryEntry> = (0..1000).map(sample_entry).collect();
        let fresh = || {
            manager
                .is_registry_cache_fresh(DAY)
                .expect("read freshness")
        };

        // A sync of nothing is not a cache.
        manager.upsert_registry_entries(&[]).expect("empty upsert");
        manager.mark_registry_sync_completed().expect("mark empty");
        assert!(!fresh());
        conn.execute("DELETE FROM mcp_registry_sync_state", [])
            .expect("clear the empty mark");

        // A cold sync that stops after its first chunk.
        manager
            .upsert_registry_entries(&entries[..500])
            .expect("first chunk");
        assert!(!fresh());

        manager
            .upsert_registry_entries(&entries)
            .expect("whole sync");
        manager.mark_registry_sync_completed().expect("mark sync");
        assert!(fresh());

        // An expired cache whose refresh rewrites its first chunk, then stops.
        let expired = (Utc::now() - chrono::Duration::hours(25)).to_rfc3339();
        conn.execute(
            "UPDATE mcp_registry_sync_state SET synced_at = ?1",
            params![expired],
        )
        .expect("expire the cache");
        assert!(!fresh());
        for entry in &mut entries[..500] {
            entry.version = Some("2.0.0".to_string());
        }
        manager
            .upsert_registry_entries(&entries[..500])
            .expect("first refresh chunk");
        assert!(!fresh());

        manager
            .upsert_registry_entries(&entries[500..])
            .expect("second refresh chunk");
        manager
            .mark_registry_sync_completed()
            .expect("mark refresh");
        assert!(fresh());

        // A fresh cache whose refresh rewrites its first chunk, then stops.
        for entry in &mut entries {
            entry.version = Some("3.0.0".to_string());
        }
        manager
            .upsert_registry_entries(&entries[..500])
            .expect("first forced chunk");
        assert!(!fresh());

        manager
            .upsert_registry_entries(&entries[500..])
            .expect("second forced chunk");
        manager
            .mark_registry_sync_completed()
            .expect("mark forced refresh");
        assert!(fresh());

        // A refresh that changes nothing leaves the mark alone.
        manager
            .upsert_registry_entries(&entries)
            .expect("unchanged refresh");
        assert!(fresh());
    }

    #[test]
    fn a_change_to_any_payload_column_rewrites_only_that_row_and_is_searchable() {
        type SetColumn = fn(&mut RegistryEntry, Option<String>);
        let columns: [(&str, SetColumn); 13] = [
            ("title", |entry, value| entry.title = value),
            ("description", |entry, value| entry.description = value),
            ("version", |entry, value| entry.version = value),
            ("icon_url", |entry, value| entry.icon_url = value),
            ("website_url", |entry, value| entry.website_url = value),
            ("repository_url", |entry, value| {
                entry.repository_url = value
            }),
            ("packages_json", |entry, value| entry.packages_json = value),
            ("remotes_json", |entry, value| entry.remotes_json = value),
            ("categories", |entry, value| entry.categories = value),
            ("keywords", |entry, value| entry.keywords = value),
            ("author", |entry, value| entry.author = value),
            ("published_at", |entry, value| entry.published_at = value),
            ("updated_at", |entry, value| entry.updated_at = value),
        ];

        let (_dir, conn) = open_registry_db();
        let manager = IntegrationManager::new(&conn);
        let mut entries: Vec<RegistryEntry> = (0..20).map(sample_entry).collect();
        manager
            .upsert_registry_entries(&entries)
            .expect("cold upsert");

        // Each column changes on its own row, to NULL and back to a value,
        // inside a chunk whose other 19 rows are unchanged.
        for (row, (column, set)) in columns.iter().enumerate() {
            for value in [None, Some(format!("changed {column}"))] {
                set(&mut entries[row], value.clone());
                let before = conn.total_changes();
                manager.upsert_registry_entries(&entries).expect("refresh");
                assert_eq!(
                    conn.total_changes() - before,
                    1,
                    "{column} becomes {value:?}"
                );
                assert_eq!(
                    stored_payload(&manager, &entries[row].name),
                    payload(&entries[row]),
                    "{column} becomes {value:?}"
                );
            }
        }

        let search = |query, category, sort| {
            manager
                .get_registry_entries(query, category, sort, 1, 0)
                .expect("search registry")
        };
        for (row, query) in [
            (0, "changed title"),
            (1, "changed description"),
            (9, "changed keywords"),
        ] {
            assert_eq!(
                names(&search(Some(query), None, None)),
                [entries[row].name.as_str()]
            );
        }
        assert_eq!(
            names(&search(None, Some("changed categories"), None)),
            [entries[8].name.as_str()]
        );
        assert_eq!(
            names(&search(None, None, Some("updated"))),
            [entries[12].name.as_str()]
        );
    }
}
