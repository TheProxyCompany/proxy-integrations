use super::*;

impl<'a> IntegrationManager<'a> {
    pub fn upsert_registry_entries(
        &self,
        entries: &[RegistryEntry],
    ) -> Result<(), IntegrationError> {
        let cached_at = Utc::now().to_rfc3339();
        let tx = self.conn.unchecked_transaction().map_err(|e| {
            IntegrationError::Other(format!("Failed to start mcp_registry transaction: {}", e))
        })?;

        {
            let mut stmt = tx
                .prepare(
                    r#"INSERT OR REPLACE INTO mcp_registry
                       (name, title, description, version, icon_url, website_url, repository_url,
                        packages_json, remotes_json, categories, keywords, author,
                        published_at, updated_at, cached_at)
                       VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)"#,
                )
                .map_err(|e| {
                    IntegrationError::Other(format!("Failed to prepare mcp_registry upsert: {}", e))
                })?;

            for entry in entries {
                stmt.execute(params![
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
                    IntegrationError::Other(format!("Failed to upsert mcp_registry entry: {}", e))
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
