use super::*;

type DisplayMetadata = (Option<String>, Option<String>, Option<String>);
type TransportRow = (String, Option<String>, Option<String>, Option<String>);
type CuratedIntegrationRow = (
    String,
    Option<String>,
    Option<String>,
    String,
    String,
    Option<String>,
    Option<String>,
    Option<String>,
);

/// Prepared MCP install payload separated from `mcp.json` disk I/O and SQLite writes.
#[derive(Debug, Clone)]
pub struct PreparedMcpInstall {
    slug: String,
    server_config: McpServerConfig,
    display_name: String,
    description: Option<String>,
    icon_url: Option<String>,
    overwrite_metadata_directly: bool,
}

impl<'a> IntegrationManager<'a> {
    fn get_recommended_auth_type_for_registry_name(
        &self,
        name: &str,
    ) -> Result<Option<AuthType>, IntegrationError> {
        let raw: Option<String> = self
            .conn
            .query_row(
                r#"SELECT auth_type
                   FROM mcps
                   WHERE id = ?1
                   LIMIT 1"#,
                params![name],
                |row| row.get(0),
            )
            .optional()
            .map_err(|e| IntegrationError::Other(format!("Query error: {}", e)))?;

        Ok(raw.map(|value| AuthType::from(value.as_str())))
    }

    fn get_recommended_transport_config_for_registry_name(
        &self,
        name: &str,
        auth_type: AuthType,
    ) -> Result<Option<McpServerConfig>, IntegrationError> {
        let row: Option<TransportRow> = self
            .conn
            .query_row(
                r#"SELECT transport_type, transport_url, transport_command, transport_args
                   FROM mcps
                   WHERE id = ?1
                   LIMIT 1"#,
                params![name],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .optional()
            .map_err(|e| IntegrationError::Other(format!("Query error: {}", e)))?;

        let Some((transport_type, transport_url, transport_command, transport_args)) = row else {
            return Ok(None);
        };

        let normalized_transport = transport_type.trim().to_ascii_lowercase();
        match normalized_transport.as_str() {
            "streamable-http" | "http" => {
                let Some(url) = transport_url
                    .map(|value| value.trim().to_string())
                    .filter(|value| !value.is_empty())
                else {
                    return Ok(None);
                };
                Ok(Some(McpServerConfig::Http {
                    url,
                    headers: BTreeMap::new(),
                    auth_type,
                    oauth_config: None,
                }))
            }
            "stdio" => {
                let Some(command) = transport_command
                    .map(|value| value.trim().to_string())
                    .filter(|value| !value.is_empty())
                else {
                    return Ok(None);
                };

                let args = match transport_args {
                    Some(raw_args) if !raw_args.trim().is_empty() => {
                        serde_json::from_str::<Vec<String>>(&raw_args).map_err(|e| {
                            IntegrationError::Other(format!(
                                "Invalid transport_args JSON for curated MCP '{}': {}",
                                name, e
                            ))
                        })?
                    }
                    _ => Vec::new(),
                };

                Ok(Some(McpServerConfig::Stdio {
                    command,
                    args,
                    env: BTreeMap::new(),
                    env_meta: BTreeMap::new(),
                    auth_type,
                    oauth_config: None,
                }))
            }
            _ => Ok(None),
        }
    }

    fn get_recommended_display_name_for_registry_name(
        &self,
        name: &str,
    ) -> Result<Option<String>, IntegrationError> {
        let display_name: Option<String> = self
            .conn
            .query_row(
                r#"SELECT name
                   FROM mcps
                   WHERE id = ?1
                   LIMIT 1"#,
                params![name],
                |row| row.get(0),
            )
            .optional()
            .map_err(|e| IntegrationError::Other(format!("Query error: {}", e)))?;

        Ok(display_name.and_then(|value| {
            let trimmed = value.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            }
        }))
    }

    fn get_curated_display_metadata_for_slug(
        &self,
        slug: &str,
    ) -> Result<DisplayMetadata, IntegrationError> {
        let row: Option<(String, Option<String>, Option<String>)> = self
            .conn
            .query_row(
                r#"SELECT name, description, icon_url
                   FROM mcps
                   WHERE id = ?1
                   LIMIT 1"#,
                params![slug],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()
            .map_err(|e| IntegrationError::Other(format!("Query error: {}", e)))?;

        let Some((name, description, icon)) = row else {
            return Ok((None, None, None));
        };

        Ok((
            normalize_optional_string(Some(name)),
            normalize_optional_string(description),
            normalize_optional_string(icon),
        ))
    }

    fn get_display_metadata_for_slug(
        &self,
        slug: &str,
    ) -> Result<DisplayMetadata, IntegrationError> {
        let registry_entry = self.get_registry_entry(slug)?;
        let mut display_name = registry_entry
            .as_ref()
            .and_then(|row| normalize_filter(row.title.as_deref()).map(|value| value.to_string()));
        let mut description = registry_entry.as_ref().and_then(|row| {
            normalize_filter(row.description.as_deref()).map(|value| value.to_string())
        });
        let mut icon = registry_entry.as_ref().and_then(|row| {
            normalize_filter(row.icon_url.as_deref()).map(|value| value.to_string())
        });

        let (curated_name, curated_description, curated_icon) =
            self.get_curated_display_metadata_for_slug(slug)?;
        if curated_name.is_some() {
            display_name = curated_name;
        }
        if curated_description.is_some() {
            description = curated_description;
        }
        if curated_icon.is_some() {
            icon = curated_icon;
        }

        Ok((display_name, description, icon))
    }

    /// Backfill friendly name / description / icon onto already-installed
    /// integrations that never got enriched, typically rows created by
    /// mcp.json import before the curated `mcps` catalog had synced. Only
    /// touches stale rows (name still equals the raw slug, or no icon) and
    /// only when the curated/registry catalog actually has metadata for that
    /// slug. Built-ins are skipped (their metadata is hardcoded). Returns the
    /// number of integrations updated.
    pub fn reenrich_stale_display_metadata(&self) -> Result<usize, IntegrationError> {
        let mut updated = 0;
        for integration in self.get_all()? {
            if integration.built_in {
                continue;
            }
            let icon_missing = integration
                .icon
                .as_deref()
                .map(str::trim)
                .is_none_or(str::is_empty);
            let name_is_raw_slug = integration.name == integration.slug;
            if !icon_missing && !name_is_raw_slug {
                continue;
            }

            let (display_name, description, icon) =
                self.get_display_metadata_for_slug(&integration.slug)?;
            // Only overwrite the name when it's still the raw slug; never clobber
            // a user/curated name that already reads nicely.
            let name = if name_is_raw_slug { display_name } else { None };
            let icon = if icon_missing { icon } else { None };
            if name.is_some() || description.is_some() || icon.is_some() {
                self.set_display_metadata_by_slug(
                    &integration.slug,
                    name.as_deref(),
                    description.as_deref(),
                    icon.as_deref(),
                )?;
                updated += 1;
            }
        }
        Ok(updated)
    }

    /// Prepare a cached MCP registry entry install (DB reads only; no writes or disk I/O).
    pub fn prepare_registry_entry_install(
        &self,
        name: &str,
    ) -> Result<PreparedMcpInstall, IntegrationError> {
        let auth_type = self
            .get_recommended_auth_type_for_registry_name(name)?
            .unwrap_or(AuthType::None);
        let entry = self.get_registry_entry(name)?;
        let server_config =
            match self.get_recommended_transport_config_for_registry_name(name, auth_type)? {
                Some(config) => config,
                None => {
                    let entry = entry.as_ref().ok_or_else(|| {
                        IntegrationError::Other(format!("Registry entry not found: {}", name))
                    })?;
                    extract_install_server_config(entry, auth_type)?
                }
            };
        let display_name = self
            .get_recommended_display_name_for_registry_name(name)?
            .or_else(|| {
                entry
                    .as_ref()
                    .and_then(|row| row.title.as_deref().map(|s| s.to_string()))
            })
            .unwrap_or_else(|| name.to_string());
        let description = entry.as_ref().and_then(|row| {
            normalize_filter(row.description.as_deref()).map(|value| value.to_string())
        });
        let icon_url = entry.as_ref().and_then(|row| {
            normalize_filter(row.icon_url.as_deref()).map(|value| value.to_string())
        });
        Ok(PreparedMcpInstall {
            slug: name.to_string(),
            server_config,
            display_name,
            description,
            icon_url,
            overwrite_metadata_directly: false,
        })
    }

    /// Write a prepared MCP install entry into local `mcp.json` and return the updated catalog.
    /// Runs disk I/O only so callers can execute it outside any SQLite write lock.
    pub fn write_prepared_mcp_install_to_catalog(
        &self,
        prepared: &PreparedMcpInstall,
    ) -> Result<McpCatalog, IntegrationError> {
        let data_dir = self.resolve_data_dir()?;
        let catalog_path = data_dir.join("mcp.json");
        let mut catalog = load_or_create_mcp_catalog(&catalog_path)?;
        catalog
            .mcp_servers
            .insert(prepared.slug.clone(), prepared.server_config.clone());
        write_mcp_catalog(&catalog_path, &catalog)?;
        Ok(catalog)
    }

    /// Commit a prepared MCP install into SQLite (pure DB writes; no disk I/O).
    pub fn commit_prepared_mcp_install_in_db(
        &self,
        prepared: &PreparedMcpInstall,
        catalog: &McpCatalog,
    ) -> Result<Integration, IntegrationError> {
        // Revive if previously uninstalled
        self.conn
            .execute(
                "UPDATE integrations SET status = 'available' WHERE slug = ? AND status = 'uninstalled'",
                params![prepared.slug],
            )
            .map_err(|e| IntegrationError::Other(format!("Failed to revive integration: {}", e)))?;

        self.sync_from_mcp_catalog(catalog)?;

        if prepared.overwrite_metadata_directly {
            let now = Utc::now().to_rfc3339();
            self.conn
                .execute(
                    "UPDATE integrations
                     SET name = ?,
                         description = ?,
                         icon = ?,
                         updated_at = ?
                     WHERE slug = ?",
                    params![
                        prepared.display_name,
                        prepared.description,
                        prepared.icon_url,
                        now,
                        prepared.slug
                    ],
                )
                .map_err(|e| {
                    IntegrationError::Other(format!(
                        "Failed to persist curated MCP metadata: {}",
                        e
                    ))
                })?;
        } else {
            self.set_display_metadata_by_slug(
                &prepared.slug,
                Some(prepared.display_name.as_str()),
                prepared.description.as_deref(),
                prepared.icon_url.as_deref(),
            )?;
        }

        self.get_by_slug(&prepared.slug)?.ok_or_else(|| {
            IntegrationError::Other("Installed integration could not be loaded".to_string())
        })
    }

    /// Install a cached MCP registry entry into mcp.json and sync integrations.
    pub fn install_registry_entry(&self, name: &str) -> Result<Integration, IntegrationError> {
        let prepared = self.prepare_registry_entry_install(name)?;
        let catalog = self.write_prepared_mcp_install_to_catalog(&prepared)?;
        self.commit_prepared_mcp_install_in_db(&prepared, &catalog)
    }

    /// Prepare a curated MCP install from the synced `mcps` table (DB reads only).
    pub fn prepare_curated_mcp_install(
        &self,
        id: &str,
    ) -> Result<PreparedMcpInstall, IntegrationError> {
        let row: Option<CuratedIntegrationRow> = self
            .conn
            .query_row(
                r#"SELECT name, description, icon_url, auth_type, transport_type, transport_url, transport_command, transport_args
                   FROM mcps
                   WHERE id = ?1
                   LIMIT 1"#,
                params![id],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        row.get(5)?,
                        row.get(6)?,
                        row.get(7)?,
                    ))
                },
            )
            .optional()
            .map_err(|e| IntegrationError::Other(format!("Query error: {}", e)))?;

        let Some((
            raw_name,
            raw_description,
            raw_icon_url,
            raw_auth_type,
            raw_transport_type,
            transport_url,
            transport_command,
            transport_args,
        )) = row
        else {
            return Err(IntegrationError::Other(format!(
                "Curated MCP not found: {}",
                id
            )));
        };

        let auth_type = AuthType::from(raw_auth_type.as_str());
        let url = transport_url.and_then(|value| {
            let trimmed = value.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            }
        });
        let command = transport_command.and_then(|value| {
            let trimmed = value.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            }
        });

        let server_config = if url.is_none() && command.is_none() {
            // Curated entry lacks transport, fall back to MCP registry cache
            match self.get_recommended_transport_config_for_registry_name(id, auth_type)? {
                Some(config) => config,
                None => {
                    // Try extracting from the registry cache entry directly
                    match self.get_registry_entry(id)? {
                        Some(entry) => extract_install_server_config(&entry, auth_type)?,
                        None => {
                            return Err(IntegrationError::Other(format!(
                                "Curated MCP '{}' has no transport config and no registry fallback",
                                id
                            )));
                        }
                    }
                }
            }
        } else {
            match raw_transport_type.trim().to_ascii_lowercase().as_str() {
                "streamable-http" | "http" => {
                    let url = url.ok_or_else(|| {
                        IntegrationError::Other(format!(
                            "Curated MCP '{}' is missing transport_url",
                            id
                        ))
                    })?;
                    McpServerConfig::Http {
                        url,
                        headers: BTreeMap::new(),
                        auth_type,
                        oauth_config: None,
                    }
                }
                "stdio" => {
                    let command = command.ok_or_else(|| {
                        IntegrationError::Other(format!(
                            "Curated MCP '{}' is missing transport_command",
                            id
                        ))
                    })?;
                    let args = match transport_args {
                        Some(raw_args) if !raw_args.trim().is_empty() => {
                            serde_json::from_str::<Vec<String>>(&raw_args).map_err(|e| {
                                IntegrationError::Other(format!(
                                    "Invalid transport_args JSON for curated MCP '{}': {}",
                                    id, e
                                ))
                            })?
                        }
                        _ => Vec::new(),
                    };
                    McpServerConfig::Stdio {
                        command,
                        args,
                        env: BTreeMap::new(),
                        env_meta: BTreeMap::new(),
                        auth_type,
                        oauth_config: None,
                    }
                }
                other => {
                    return Err(IntegrationError::Other(format!(
                        "Curated MCP '{}' has unsupported transport type '{}'",
                        id, other
                    )));
                }
            }
        };

        let display_name = {
            let trimmed = raw_name.trim();
            if trimmed.is_empty() {
                id.to_string()
            } else {
                trimmed.to_string()
            }
        };
        let description =
            normalize_filter(raw_description.as_deref()).map(|value| value.to_string());
        let icon_url = normalize_filter(raw_icon_url.as_deref()).map(|value| value.to_string());
        Ok(PreparedMcpInstall {
            slug: id.to_string(),
            server_config,
            display_name,
            description,
            icon_url,
            overwrite_metadata_directly: true,
        })
    }

    /// Install a curated MCP from the synced `mcps` table by `id`.
    pub fn install_curated_mcp(&self, id: &str) -> Result<Integration, IntegrationError> {
        let prepared = self.prepare_curated_mcp_install(id)?;
        let catalog = self.write_prepared_mcp_install_to_catalog(&prepared)?;
        self.commit_prepared_mcp_install_in_db(&prepared, &catalog)
    }

    /// Sync integration configuration from the file-based MCP catalog.
    /// The catalog is authoritative for transport config; DB keeps runtime state.
    pub fn sync_from_mcp_catalog(&self, catalog: &McpCatalog) -> Result<(), IntegrationError> {
        let existing = self.get_all()?;
        let mut existing_by_slug = HashMap::new();
        for integration in existing {
            existing_by_slug.insert(integration.slug.clone(), integration);
        }

        let now = Utc::now().to_rfc3339();

        for (slug, server) in &catalog.mcp_servers {
            let (transport, transport_config, auth_type, oauth_config) = match server {
                McpServerConfig::Stdio {
                    command,
                    args,
                    env,
                    env_meta,
                    auth_type,
                    oauth_config,
                } => {
                    let env = env
                        .iter()
                        .map(|(k, v)| (k.clone(), v.clone()))
                        .collect::<HashMap<_, _>>();
                    let env_meta = env_meta
                        .iter()
                        .map(|(k, v)| (k.clone(), v.clone()))
                        .collect::<HashMap<_, _>>();
                    (
                        Transport::Stdio,
                        TransportConfig::Stdio {
                            command: command.clone(),
                            args: args.clone(),
                            env,
                            env_meta,
                        },
                        *auth_type,
                        oauth_config.clone(),
                    )
                }
                McpServerConfig::Http {
                    url,
                    headers,
                    auth_type,
                    oauth_config,
                } => {
                    let headers = headers
                        .iter()
                        .map(|(k, v)| (k.clone(), v.clone()))
                        .collect::<HashMap<_, _>>();
                    (
                        Transport::Http,
                        TransportConfig::Http {
                            url: url.clone(),
                            headers,
                        },
                        *auth_type,
                        oauth_config.clone(),
                    )
                }
            };
            let transport_config_json = serde_json::to_string(&transport_config)?;
            let oauth_config_json = oauth_config
                .as_ref()
                .map(serde_json::to_string)
                .transpose()?;

            if existing_by_slug.contains_key(slug) {
                self.conn
                    .execute(
                        r#"UPDATE integrations
                           SET auth_type = ?,
                               oauth_config = ?,
                               transport = ?,
                               transport_config = ?,
                               updated_at = ?
                           WHERE slug = ? AND status != 'uninstalled'"#,
                        params![
                            auth_type.as_str(),
                            oauth_config_json,
                            transport.as_str(),
                            transport_config_json,
                            now,
                            slug
                        ],
                    )
                    .map_err(|e| {
                        IntegrationError::Other(format!("Failed to sync integration: {}", e))
                    })?;
            } else {
                let id = format!("int_{}", &Uuid::new_v4().to_string().replace("-", "")[..12]);
                self.conn
                    .execute(
                        r#"INSERT INTO integrations
                           (id, name, slug, auth_type, oauth_config, transport, transport_config,
                            status, created_at, updated_at)
                           VALUES (?, ?, ?, ?, ?, ?, ?, 'available', ?, ?)
                           ON CONFLICT(slug) DO UPDATE SET
                               auth_type = excluded.auth_type,
                               oauth_config = excluded.oauth_config,
                               transport = excluded.transport,
                               transport_config = excluded.transport_config,
                               updated_at = excluded.updated_at
                           WHERE status != 'uninstalled'"#,
                        params![
                            id,
                            slug,
                            slug,
                            auth_type.as_str(),
                            oauth_config_json,
                            transport.as_str(),
                            transport_config_json,
                            now,
                            now
                        ],
                    )
                    .map_err(|e| {
                        IntegrationError::Other(format!("Failed to insert integration: {}", e))
                    })?;

                let (display_name, description, icon) = self.get_display_metadata_for_slug(slug)?;
                if display_name.is_some() || description.is_some() || icon.is_some() {
                    self.set_display_metadata_by_slug(
                        slug,
                        display_name.as_deref(),
                        description.as_deref(),
                        icon.as_deref(),
                    )?;
                }
            }
        }

        // NOTE: We intentionally do NOT delete integrations absent from the catalog.
        // The integrations table is the source of truth for installed state.
        // Deletions only happen through explicit user uninstall.

        // Backfill any rows that were imported before curated metadata was
        // available (the existing-row branch above only refreshes transport).
        self.reenrich_stale_display_metadata()?;

        Ok(())
    }
}

fn normalize_optional_string(value: Option<String>) -> Option<String> {
    value.and_then(|text| {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_string())
        }
    })
}

fn extract_install_server_config(
    entry: &RegistryEntry,
    auth_type: AuthType,
) -> Result<McpServerConfig, IntegrationError> {
    if let Some(config) = entry
        .packages_json
        .as_deref()
        .and_then(|packages| extract_stdio_from_packages(packages, auth_type))
    {
        return Ok(config);
    }

    if let Some(config) = entry
        .remotes_json
        .as_deref()
        .and_then(|remotes| extract_http_from_remotes(remotes, auth_type))
    {
        return Ok(config);
    }

    Err(IntegrationError::Other(format!(
        "No viable stdio package or remote URL found for registry entry '{}'",
        entry.name
    )))
}

fn extract_stdio_from_packages(
    packages_json: &str,
    auth_type: AuthType,
) -> Option<McpServerConfig> {
    let packages: Vec<serde_json::Value> = serde_json::from_str(packages_json).ok()?;

    for package in packages {
        let registry_type = package
            .get("registryType")
            .and_then(|value| value.as_str())
            .map(|value| value.to_ascii_lowercase());
        let Some(registry_type) = registry_type else {
            continue;
        };
        if registry_type != "npm" && registry_type != "pypi" {
            continue;
        }

        let transport_type = package
            .get("transport")
            .and_then(|value| value.get("type"))
            .and_then(|value| value.as_str())
            .map(|value| value.to_ascii_lowercase());
        if transport_type.as_deref() != Some("stdio") {
            continue;
        }

        let runtime_hint = package
            .get("runtimeHint")
            .and_then(|value| value.as_str())
            .map(|value| value.trim().to_string());
        let Some(runtime_hint) = runtime_hint.filter(|value| !value.is_empty()) else {
            continue;
        };

        let package_name = package
            .get("identifier")
            .or_else(|| package.get("packageName"))
            .or_else(|| package.get("name"))
            .or_else(|| package.get("package"))
            .and_then(|value| value.as_str())
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty());
        let Some(mut package_name) = package_name else {
            continue;
        };

        let version = package
            .get("version")
            .and_then(|value| value.as_str())
            .map(|value| value.trim())
            .filter(|value| !value.is_empty());
        if let Some(version) = version {
            if registry_type == "npm" && !package_name.contains('@') {
                package_name = format!("{}@{}", package_name, version);
            }
        }

        let (command, mut args) = parse_runtime_hint(&runtime_hint);
        if command.is_empty() {
            continue;
        }

        let extracted_env = extract_stdio_env_from_package(&package);

        if command == "npx" && args.is_empty() {
            args.push("-y".to_string());
        }
        args.push(package_name);

        return Some(McpServerConfig::Stdio {
            command,
            args,
            env: extracted_env.values,
            env_meta: extracted_env.meta,
            auth_type,
            oauth_config: None,
        });
    }

    None
}

fn extract_http_from_remotes(remotes_json: &str, auth_type: AuthType) -> Option<McpServerConfig> {
    let remotes: Vec<serde_json::Value> = serde_json::from_str(remotes_json).ok()?;

    for remote in remotes {
        let url = remote
            .get("url")
            .and_then(|value| value.as_str())
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty());
        let Some(url) = url else {
            continue;
        };

        let mut headers = BTreeMap::new();
        if let Some(object) = remote.get("headers").and_then(|value| value.as_object()) {
            for (key, value) in object {
                if let Some(text) = value.as_str() {
                    headers.insert(key.clone(), text.to_string());
                }
            }
        }

        return Some(McpServerConfig::Http {
            url,
            headers,
            auth_type,
            oauth_config: None,
        });
    }

    None
}

fn parse_runtime_hint(runtime_hint: &str) -> (String, Vec<String>) {
    let mut parts = runtime_hint.split_whitespace().map(str::to_string);
    let command = parts.next().unwrap_or_default();
    let args = parts.collect::<Vec<_>>();
    (command, args)
}

struct ExtractedEnv {
    values: BTreeMap<String, String>,
    meta: BTreeMap<String, EnvVarMeta>,
}

fn extract_stdio_env_from_package(package: &serde_json::Value) -> ExtractedEnv {
    let mut values = BTreeMap::new();
    let mut meta = BTreeMap::new();

    let env_candidates = [
        package.get("transport").and_then(|value| value.get("env")),
        package.get("env"),
    ];

    for candidate in env_candidates.into_iter().flatten() {
        if let Some(object) = candidate.as_object() {
            for (key, value) in object {
                let env_value = if let Some(text) = value.as_str() {
                    text.to_string()
                } else if value.is_null() {
                    String::new()
                } else {
                    value.to_string()
                };
                values.insert(key.clone(), env_value);
                meta.entry(key.clone()).or_insert_with(EnvVarMeta::default);
            }
        }
    }

    let meta_candidates = [
        package.get("environmentVariables"),
        package
            .get("transport")
            .and_then(|value| value.get("environmentVariables")),
    ];

    for candidate in meta_candidates.into_iter().flatten() {
        let Some(entries) = candidate.as_array() else {
            continue;
        };

        for entry in entries {
            let Some(name) = entry.get("name").and_then(|value| value.as_str()) else {
                continue;
            };
            let name = name.trim();
            if name.is_empty() {
                continue;
            }

            let default_value = entry
                .get("default")
                .and_then(|value| value.as_str())
                .unwrap_or("")
                .to_string();
            values.entry(name.to_string()).or_insert(default_value);

            let is_secret = entry
                .get("isSecret")
                .and_then(|value| value.as_bool())
                .unwrap_or(false);
            let is_required = entry
                .get("isRequired")
                .and_then(|value| value.as_bool())
                .unwrap_or(false);
            let description = entry
                .get("description")
                .and_then(|value| value.as_str())
                .map(|value| value.to_string());

            meta.insert(
                name.to_string(),
                EnvVarMeta {
                    is_secret,
                    is_required,
                    description,
                },
            );
        }
    }

    ExtractedEnv { values, meta }
}
