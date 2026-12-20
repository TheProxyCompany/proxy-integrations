use super::*;
use sha2::{Digest, Sha256};

fn db_err(context: &str, err: impl std::fmt::Display) -> IntegrationError {
    IntegrationError::Other(format!("{context}: {err}"))
}

macro_rules! builtin_http_integration {
    ($fn_name:ident, $id:ident, $slug:ident, $name:ident, $desc:ident, $url_fn:ident) => {
        builtin_http_integration!(
            $fn_name,
            $id,
            $slug,
            $name,
            $desc,
            default_proxy_mcp_port(),
            $url_fn
        );
    };
    ($fn_name:ident, $id:ident, $slug:ident, $name:ident, $desc:ident, $default_port:expr, $url_fn:ident) => {
        pub fn $fn_name(&self, port: Option<u16>) -> Result<Integration, IntegrationError> {
            self.ensure_builtin_http_integration(
                $id,
                $slug,
                $name,
                $desc,
                port,
                $default_port,
                $url_fn,
            )
        }
    };
}

impl<'a> IntegrationManager<'a> {
    pub fn new(conn: &'a Connection) -> Self {
        Self { conn }
    }

    pub fn init_schema(&self) -> Result<(), IntegrationError> {
        schema::init_schema(self.conn)
    }

    pub fn init_registry_schema(&self) -> Result<(), IntegrationError> {
        schema::init_registry_schema(self.conn)
    }

    pub fn get_all(&self) -> Result<Vec<Integration>, IntegrationError> {
        schema::get_all_integrations(self.conn)
    }

    pub fn get(&self, id: &str) -> Result<Option<Integration>, IntegrationError> {
        schema::get_integration(self.conn, id)
    }

    pub fn get_by_slug(&self, slug: &str) -> Result<Option<Integration>, IntegrationError> {
        schema::get_integration_by_slug(self.conn, slug)
    }

    builtin_http_integration!(
        ensure_builtin_proxy_mcp,
        PROXY_MCP_INTEGRATION_ID,
        PROXY_MCP_SLUG,
        PROXY_MCP_NAME,
        PROXY_MCP_DESCRIPTION,
        proxy_mcp_url
    );
    builtin_http_integration!(
        ensure_builtin_proxy_feedback,
        PROXY_FEEDBACK_INTEGRATION_ID,
        PROXY_FEEDBACK_SLUG,
        PROXY_FEEDBACK_NAME,
        PROXY_FEEDBACK_DESCRIPTION,
        proxy_feedback_url
    );
    builtin_http_integration!(
        ensure_builtin_party_mcp,
        PARTY_MCP_INTEGRATION_ID,
        PARTY_MCP_SLUG,
        PARTY_MCP_NAME,
        PARTY_MCP_DESCRIPTION,
        default_party_mcp_port(),
        party_mcp_url
    );
    builtin_http_integration!(
        ensure_builtin_advisor_mcp,
        ADVISOR_MCP_INTEGRATION_ID,
        ADVISOR_MCP_SLUG,
        ADVISOR_MCP_NAME,
        ADVISOR_MCP_DESCRIPTION,
        advisor_mcp_url
    );
    builtin_http_integration!(
        ensure_builtin_images_mcp,
        IMAGES_MCP_INTEGRATION_ID,
        IMAGES_MCP_SLUG,
        IMAGES_MCP_NAME,
        IMAGES_MCP_DESCRIPTION,
        images_mcp_url
    );
    builtin_http_integration!(
        ensure_builtin_messages_mcp,
        MESSAGES_MCP_INTEGRATION_ID,
        MESSAGES_MCP_SLUG,
        MESSAGES_MCP_NAME,
        MESSAGES_MCP_DESCRIPTION,
        messages_mcp_url
    );
    builtin_http_integration!(
        ensure_builtin_mail_mcp,
        MAIL_MCP_INTEGRATION_ID,
        MAIL_MCP_SLUG,
        MAIL_MCP_NAME,
        MAIL_MCP_DESCRIPTION,
        mail_mcp_url
    );
    builtin_http_integration!(
        ensure_builtin_calendar_mcp,
        CALENDAR_MCP_INTEGRATION_ID,
        CALENDAR_MCP_SLUG,
        CALENDAR_MCP_NAME,
        CALENDAR_MCP_DESCRIPTION,
        calendar_mcp_url
    );
    builtin_http_integration!(
        ensure_builtin_health_mcp,
        HEALTH_MCP_INTEGRATION_ID,
        HEALTH_MCP_SLUG,
        HEALTH_MCP_NAME,
        HEALTH_MCP_DESCRIPTION,
        health_mcp_url
    );
    builtin_http_integration!(
        ensure_builtin_computer_use,
        COMPUTER_USE_INTEGRATION_ID,
        COMPUTER_USE_SLUG,
        COMPUTER_USE_NAME,
        COMPUTER_USE_DESCRIPTION,
        default_computer_mcp_port(),
        computer_mcp_url
    );

    pub fn import_external_mcp_configs(&self) -> Result<ImportResult, IntegrationError> {
        super::import_external_mcp_configs(self.conn)
    }

    pub fn set_name_by_slug(&self, slug: &str, name: &str) -> Result<(), IntegrationError> {
        let normalized_name = normalize_filter(Some(name)).ok_or_else(|| {
            IntegrationError::Other("Integration name cannot be empty".to_string())
        })?;
        self.set_display_metadata_by_slug(slug, Some(normalized_name), None, None)
    }

    pub(super) fn set_display_metadata_by_slug(
        &self,
        slug: &str,
        name: Option<&str>,
        description: Option<&str>,
        icon: Option<&str>,
    ) -> Result<(), IntegrationError> {
        let now = Utc::now().to_rfc3339();
        self.conn
            .execute(
                "UPDATE integrations SET name = COALESCE(?1, name), description = COALESCE(?2, description),
                 icon = COALESCE(?3, icon), updated_at = ?4 WHERE slug = ?5",
                params![name, description, icon, now, slug],
            )
            .map_err(|e| db_err("Failed to update integration display metadata", e))?;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn ensure_builtin_http_integration(
        &self,
        integration_id: &str,
        slug: &str,
        name: &str,
        description: &str,
        port: Option<u16>,
        default_port: u16,
        url_fn: fn(u16) -> String,
    ) -> Result<Integration, IntegrationError> {
        let existing = self.get_by_slug(slug)?;
        let transport_config = match (
            port.map(url_fn),
            existing
                .as_ref()
                .and_then(|integration| integration.transport_config.clone()),
        ) {
            (None, Some(cfg @ TransportConfig::Http { .. })) => cfg,
            (url, _) => TransportConfig::Http {
                url: url.unwrap_or_else(|| url_fn(default_port)),
                headers: HashMap::new(),
            },
        };
        let transport_config_json = serde_json::to_string(&transport_config)?;
        let now = Utc::now().to_rfc3339();

        if existing.is_some() {
            self.conn
                .execute(
                    "UPDATE integrations SET name = ?1, description = ?2, auth_type = ?3,
                     oauth_config = NULL, credential_key = NULL, oauth_expires_at = NULL,
                     transport = ?4, transport_config = ?5, status = 'connected',
                     error_message = NULL, built_in = 1, updated_at = ?6,
                     connected_at = COALESCE(connected_at, ?6) WHERE slug = ?7",
                    params![
                        name,
                        description,
                        AuthType::None.as_str(),
                        Transport::Http.as_str(),
                        transport_config_json,
                        now,
                        slug,
                    ],
                )
                .map_err(|e| {
                    db_err(
                        &format!("Failed to update built-in integration '{slug}'"),
                        e,
                    )
                })?;
        } else {
            self.conn
                .execute(
                    "INSERT INTO integrations (id, name, slug, description, auth_type, transport,
                     transport_config, status, created_at, updated_at, connected_at, built_in)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'connected', ?8, ?8, ?8, 1)",
                    params![
                        integration_id,
                        name,
                        slug,
                        description,
                        AuthType::None.as_str(),
                        Transport::Http.as_str(),
                        transport_config_json,
                        now,
                    ],
                )
                .map_err(|e| {
                    db_err(
                        &format!("Failed to insert built-in integration '{slug}'"),
                        e,
                    )
                })?;
        }

        self.get_by_slug(slug)?.ok_or_else(|| {
            IntegrationError::Other(format!("Built-in integration '{slug}' could not be loaded"))
        })
    }

    pub fn get_connected(&self) -> Result<Vec<Integration>, IntegrationError> {
        schema::get_connected_integrations(self.conn)
    }

    pub fn get_cloud_accounts(
        &self,
        provider: Option<&str>,
    ) -> Result<Vec<CloudAccount>, IntegrationError> {
        schema::get_cloud_accounts(self.conn, provider)
    }

    /// Remove one connected cloud account and its integration grants, returning its Keychain key.
    pub fn disconnect_cloud_account(&self, account_id: &str) -> Result<String, IntegrationError> {
        let tx = rusqlite::Transaction::new_unchecked(
            self.conn,
            rusqlite::TransactionBehavior::Immediate,
        )
        .map_err(|e| db_err("Failed to begin cloud account disconnect", e))?;
        let credential_key: String = tx
            .query_row(
                "SELECT credential_key FROM cloud_accounts WHERE id = ?1",
                params![account_id],
                |row| row.get(0),
            )
            .optional()
            .map_err(|e| db_err("Failed to load cloud account", e))?
            .ok_or_else(|| {
                IntegrationError::Other(format!("Cloud account '{account_id}' was not found"))
            })?;

        let grant_ids = {
            let mut stmt = tx
                .prepare("SELECT integration_id FROM cloud_account_grants WHERE account_id = ?1")
                .map_err(|e| db_err("Failed to load account grants", e))?;
            let rows = stmt
                .query_map(params![account_id], |row| row.get::<_, String>(0))
                .map_err(|e| db_err("Failed to query account grants", e))?;
            rows.collect::<Result<Vec<_>, _>>()
                .map_err(|e| db_err("Failed to decode account grants", e))?
        };

        tx.execute(
            "DELETE FROM cloud_accounts WHERE id = ?1",
            params![account_id],
        )
        .map_err(|e| db_err("Failed to delete cloud account", e))?;

        let now = Utc::now().to_rfc3339();
        for integration_id in grant_ids {
            let has_connected_grant: bool = tx
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM cloud_account_grants WHERE integration_id = ?1 AND status = 'connected')",
                    params![integration_id],
                    |row| row.get(0),
                )
                .map_err(|e| db_err("Failed to inspect remaining account grants", e))?;

            tx.execute(
                "UPDATE integrations
                 SET status = CASE WHEN ?1 THEN 'connected' ELSE 'available' END,
                     credential_key = CASE WHEN ?1 THEN credential_key ELSE NULL END,
                     oauth_expires_at = CASE WHEN ?1 THEN oauth_expires_at ELSE NULL END,
                     oauth_state = CASE WHEN ?1 THEN oauth_state ELSE NULL END,
                     connected_at = CASE WHEN ?1 THEN connected_at ELSE NULL END,
                     error_message = NULL, updated_at = ?2 WHERE id = ?3",
                params![has_connected_grant, now, integration_id],
            )
            .map_err(|e| db_err("Failed to refresh shared integration status", e))?;
        }

        tx.commit()
            .map_err(|e| db_err("Failed to commit cloud account disconnect", e))?;
        Ok(credential_key)
    }

    pub fn find_cloud_account_by_credential_key(
        &self,
        credential_key: &str,
    ) -> Result<Option<CloudAccount>, IntegrationError> {
        schema::find_cloud_account_by_credential_key(self.conn, credential_key)
    }

    pub fn start_oauth_flow(&self, integration_id: &str) -> Result<String, IntegrationError> {
        self.start_oauth_flow_with_redirect_uri(integration_id, None)
    }

    pub fn start_oauth_flow_with_redirect_uri(
        &self,
        integration_id: &str,
        redirect_uri: Option<&str>,
    ) -> Result<String, IntegrationError> {
        let integration = self
            .get(integration_id)?
            .ok_or_else(|| IntegrationError::Other("Integration not found".to_string()))?;

        if integration.auth_type != AuthType::OAuth2 {
            return Err(IntegrationError::Other(
                "Integration does not use OAuth".to_string(),
            ));
        }

        let oauth_config = match integration.oauth_config.clone() {
            Some(config) => config,
            None => {
                let config = self.discover_oauth_for_http_integration(
                    &integration,
                    "OAuth discovery requires an HTTP MCP transport",
                )?;
                self.store_oauth_config(integration_id, &config)?;
                config
            }
        };
        if super::oauth_config_requires_client_credentials(&oauth_config) {
            return Err(IntegrationError::Other(
                "OAuth client configuration is missing for this MCP provider.".to_string(),
            ));
        }

        self.store_pending_oauth_flow(integration_id, oauth_config, redirect_uri, None)
    }

    /// Start an OAuth flow for a registered cloud provider, parking the pending
    /// state on the provider's anchor integration `oauth_state` column.
    pub fn start_provider_oauth_flow(
        &self,
        provider: &str,
        redirect_uri: Option<&str>,
    ) -> Result<String, IntegrationError> {
        let oauth_config = provider_oauth_config(provider)?;
        if super::oauth_config_requires_client_credentials(&oauth_config) {
            return Err(IntegrationError::Other(format!(
                "OAuth provider '{provider}' is missing Proxy client configuration."
            )));
        }

        let anchor_slug = provider_anchor_slug(provider)?;
        let anchor = self.get_by_slug(anchor_slug)?.ok_or_else(|| {
            IntegrationError::Other(format!(
                "{anchor_slug} integration is not seeded for provider OAuth"
            ))
        })?;

        self.store_pending_oauth_flow(&anchor.id, oauth_config, redirect_uri, Some(provider))
    }

    fn store_pending_oauth_flow(
        &self,
        integration_id: &str,
        oauth_config: OAuthConfig,
        redirect_uri: Option<&str>,
        provider: Option<&str>,
    ) -> Result<String, IntegrationError> {
        let redirect_uri = redirect_uri
            .map(validate_loopback_redirect_uri)
            .transpose()?;
        let flow = OAuthFlow::new(oauth_config);
        let (auth_url, mut pending_state) = flow.generate_auth_url_with_redirect_uri(redirect_uri);
        pending_state.provider = provider.map(str::to_string);
        let pending_state_json = serde_json::to_string(&pending_state).map_err(|e| {
            IntegrationError::Other(format!("Failed to serialize OAuth state: {e}"))
        })?;

        self.conn
            .execute(
                "UPDATE integrations SET oauth_state = ?, status = 'pending' WHERE id = ?",
                params![pending_state_json, integration_id],
            )
            .map_err(|e| IntegrationError::Other(format!("Failed to store OAuth state: {e}")))?;

        Ok(auth_url)
    }

    fn discover_oauth_for_http_integration(
        &self,
        integration: &Integration,
        err_context: &str,
    ) -> Result<OAuthConfig, IntegrationError> {
        let Some(TransportConfig::Http { url, .. }) = integration.transport_config.as_ref() else {
            return Err(IntegrationError::Other(err_context.to_string()));
        };
        let runtime = tokio::runtime::Runtime::new().map_err(|e| {
            IntegrationError::Other(format!("Failed to create OAuth discovery runtime: {e}"))
        })?;
        runtime.block_on(super::discover_oauth_config(url))
    }

    pub fn discover_oauth_for_integration(
        &self,
        integration_id: &str,
    ) -> Result<(), IntegrationError> {
        let integration = self
            .get(integration_id)?
            .ok_or_else(|| IntegrationError::Other("Integration not found".to_string()))?;
        let config = self.discover_oauth_for_http_integration(
            &integration,
            "OAuth discovery requires an HTTP MCP transport",
        )?;
        self.store_oauth_config(integration_id, &config)
    }

    pub fn configure_oauth_client(
        &self,
        integration_id: &str,
        client_id: &str,
        client_secret: Option<&str>,
    ) -> Result<(), IntegrationError> {
        let integration = self
            .get(integration_id)?
            .ok_or_else(|| IntegrationError::Other("Integration not found".to_string()))?;
        let config = match integration.oauth_config.clone() {
            Some(config) => config,
            None => self.discover_oauth_for_http_integration(
                &integration,
                "OAuth configuration requires an HTTP MCP transport",
            )?,
        };
        let config = super::configured_oauth_config(config, client_id, client_secret)?;
        self.store_oauth_config(integration_id, &config)
    }

    fn store_oauth_config(
        &self,
        integration_id: &str,
        config: &OAuthConfig,
    ) -> Result<(), IntegrationError> {
        let oauth_config_json = serde_json::to_string(config)?;
        let now = Utc::now().to_rfc3339();
        self.conn
            .execute(
                "UPDATE integrations SET auth_type = ?1, oauth_config = ?2, status = 'available',
                 error_message = NULL, updated_at = ?3 WHERE id = ?4",
                params![
                    AuthType::OAuth2.as_str(),
                    oauth_config_json,
                    now,
                    integration_id
                ],
            )
            .map_err(|e| db_err("Failed to store OAuth config", e))?;
        Ok(())
    }

    pub fn find_pending_oauth_flow(
        &self,
        state: &str,
    ) -> Result<Option<(Integration, OAuthPendingState)>, IntegrationError> {
        for integration in self.get_all()? {
            let raw_state = self
                .conn
                .query_row(
                    "SELECT oauth_state FROM integrations WHERE id = ?1",
                    params![integration.id],
                    |row| row.get::<_, Option<String>>(0),
                )
                .optional()
                .map(Option::flatten)
                .map_err(|e| db_err("Failed to query OAuth state", e))?;

            let Some(raw_state) = raw_state else {
                continue;
            };
            let pending = super::decode_pending_state(&raw_state);
            if pending.state == state {
                return Ok(Some((integration, pending)));
            }
        }
        Ok(None)
    }

    pub fn mark_oauth_connected(
        &self,
        id: &str,
        credential_key: &str,
        expires_at: Option<&str>,
    ) -> Result<(), IntegrationError> {
        let now = Utc::now().to_rfc3339();
        self.conn
            .execute(
                "UPDATE integrations SET status = 'connected', credential_key = ?1,
                 oauth_expires_at = ?2, oauth_state = NULL,
                 connected_at = COALESCE(connected_at, ?3), error_message = NULL,
                 updated_at = ?3 WHERE id = ?4",
                params![credential_key, expires_at, now, id],
            )
            .map_err(|e| db_err("Failed to mark OAuth integration connected", e))?;
        Ok(())
    }

    pub fn mark_oauth_connected_with_account(
        &self,
        id: &str,
        credential_key: &str,
        expires_at: Option<&str>,
        account: Option<&OAuthAccountIdentity>,
        grant_integration_ids: &[String],
        scopes: &[String],
    ) -> Result<(), IntegrationError> {
        let Some(account) = account else {
            return self.mark_oauth_connected(id, credential_key, expires_at);
        };

        let now = Utc::now().to_rfc3339();
        let account_id = cloud_account_id(&account.provider, &account.provider_account_id);
        let scopes_json = serde_json::to_string(scopes)?;
        let mut grant_ids = if grant_integration_ids.is_empty() {
            vec![id.to_string()]
        } else {
            grant_integration_ids.to_vec()
        };
        if !grant_ids.iter().any(|grant_id| grant_id == id) {
            grant_ids.push(id.to_string());
        }
        grant_ids.sort();
        grant_ids.dedup();

        let tx = rusqlite::Transaction::new_unchecked(
            self.conn,
            rusqlite::TransactionBehavior::Immediate,
        )
        .map_err(|e| db_err("Failed to begin OAuth account transaction", e))?;

        let anchor_exists: bool = tx
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM integrations WHERE id = ?1)",
                params![id],
                |row| row.get(0),
            )
            .map_err(|e| db_err("Failed to validate OAuth anchor", e))?;
        if !anchor_exists {
            return Err(IntegrationError::Other(format!(
                "OAuth anchor integration '{id}' does not exist"
            )));
        }

        tx.execute(
            "INSERT INTO cloud_accounts (id, provider, provider_account_id, email, display_name,
             avatar_url, credential_key, scopes, status, error_message, connected_at, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 'connected', NULL, ?9, ?9, ?9)
             ON CONFLICT(provider, provider_account_id) DO UPDATE SET
                 email = excluded.email, display_name = excluded.display_name,
                 avatar_url = excluded.avatar_url, credential_key = excluded.credential_key,
                 scopes = excluded.scopes, status = 'connected', error_message = NULL,
                 connected_at = COALESCE(cloud_accounts.connected_at, excluded.connected_at),
                 updated_at = excluded.updated_at",
            params![
                account_id,
                account.provider,
                account.provider_account_id,
                account.email,
                account.display_name,
                account.avatar_url,
                credential_key,
                scopes_json,
                now,
            ],
        )
        .map_err(|e| db_err("Failed to upsert cloud account", e))?;

        for integration_id in grant_ids {
            tx.execute(
                "INSERT INTO cloud_account_grants (account_id, integration_id, credential_key, scopes,
                 status, connected_at, updated_at) VALUES (?1, ?2, ?3, ?4, 'connected', ?5, ?5)
                 ON CONFLICT(account_id, integration_id) DO UPDATE SET
                     credential_key = excluded.credential_key, scopes = excluded.scopes,
                     status = 'connected',
                     connected_at = COALESCE(cloud_account_grants.connected_at, excluded.connected_at),
                     updated_at = excluded.updated_at",
                params![account_id, integration_id, credential_key, scopes_json, now],
            )
            .map_err(|e| db_err("Failed to upsert cloud account grant", e))?;

            tx.execute(
                "UPDATE integrations SET status = 'connected',
                 oauth_state = CASE WHEN id = ?1 THEN NULL ELSE oauth_state END,
                 connected_at = COALESCE(connected_at, ?2), error_message = NULL,
                 updated_at = ?2 WHERE id = ?3",
                params![id, now, integration_id],
            )
            .map_err(|e| db_err("Failed to mark OAuth integration connected for account", e))?;
        }

        tx.commit()
            .map_err(|e| db_err("Failed to commit OAuth account connection", e))?;
        Ok(())
    }

    /// `credential_key` is a Keychain key name (e.g. `mcp-{id}`), not the secret.
    pub fn mark_connected(
        &self,
        id: &str,
        credential_key: Option<&str>,
    ) -> Result<(), IntegrationError> {
        let now = Utc::now().to_rfc3339();
        self.conn
            .execute(
                "UPDATE integrations SET status = 'connected', credential_key = ?,
                 connected_at = ?, error_message = NULL, updated_at = ? WHERE id = ?",
                params![credential_key, now, now, id],
            )
            .map_err(|e| db_err("Failed to mark integration connected", e))?;
        Ok(())
    }

    /// Preserves `credential_key` so auto-reconnect can restore the connection.
    pub fn mark_disconnected(&self, id: &str) -> Result<(), IntegrationError> {
        let now = Utc::now().to_rfc3339();
        self.conn
            .execute(
                "UPDATE integrations SET status = 'available', connected_at = NULL,
                 error_message = NULL, updated_at = ? WHERE id = ?",
                params![now, id],
            )
            .map_err(|e| db_err("Failed to mark integration disconnected", e))?;
        Ok(())
    }

    /// Status is unchanged so reconnect-at-launch can retry.
    pub fn mark_error(&self, id: &str, error_message: &str) -> Result<(), IntegrationError> {
        let now = Utc::now().to_rfc3339();
        self.conn
            .execute(
                "UPDATE integrations SET error_message = ?, updated_at = ? WHERE id = ?",
                params![error_message, now, id],
            )
            .map_err(|e| db_err("Failed to mark integration error", e))?;
        Ok(())
    }

    pub fn add(
        &self,
        name: &str,
        slug: &str,
        transport: Transport,
        transport_config: TransportConfig,
        auth_type: AuthType,
        oauth_config: Option<OAuthConfig>,
    ) -> Result<Integration, IntegrationError> {
        let id = format!("int_{}", &Uuid::new_v4().simple().to_string()[..12]);
        let now = Utc::now().to_rfc3339();

        let oauth_config_json = oauth_config
            .as_ref()
            .map(serde_json::to_string)
            .transpose()
            .map_err(|e| db_err("Failed to serialize OAuth config", e))?;
        let transport_config_json = serde_json::to_string(&transport_config)
            .map_err(|e| db_err("Failed to serialize transport config", e))?;

        self.conn
            .execute(
                "INSERT INTO integrations (id, name, slug, auth_type, oauth_config, transport,
                 transport_config, status, created_at, updated_at)
                 VALUES (?, ?, ?, ?, ?, ?, ?, 'available', ?, ?)",
                params![
                    id,
                    name,
                    slug,
                    auth_type.as_str(),
                    oauth_config_json,
                    transport.as_str(),
                    transport_config_json,
                    now,
                    now,
                ],
            )
            .map_err(|e| db_err("Failed to add integration", e))?;

        self.get(&id)?.ok_or_else(|| {
            IntegrationError::Other("Failed to retrieve created integration".to_string())
        })
    }

    /// Mark the integration uninstalled to block re-import and remove it from mcp.json.
    pub fn delete(&self, integration_id: &str) -> Result<(), IntegrationError> {
        let integration = self.get(integration_id)?;
        if let Some(ref integration) = integration {
            if is_builtin_integration_slug(&integration.slug) {
                return Err(IntegrationError::Other(
                    "Built-in integrations cannot be deleted".to_string(),
                ));
            }
        }

        let now = Utc::now().to_rfc3339();
        self.conn
            .execute(
                "UPDATE integrations SET status = 'uninstalled', credential_key = NULL,
                 connected_at = NULL, error_message = NULL, updated_at = ? WHERE id = ?",
                params![now, integration_id],
            )
            .map_err(|e| db_err("Failed to uninstall integration", e))?;

        if let Some(integration) = integration {
            if let Ok(data_dir) = self.resolve_data_dir() {
                let catalog_path = data_dir.join("mcp.json");
                if let Ok(mut catalog) = load_or_create_mcp_catalog(&catalog_path) {
                    if catalog.mcp_servers.remove(&integration.slug).is_some() {
                        let _ = write_mcp_catalog(&catalog_path, &catalog);
                    }
                }
            }
        }

        Ok(())
    }

    pub fn equip_to_loadout(
        &self,
        loadout_id: &str,
        integration_id: &str,
    ) -> Result<(), IntegrationError> {
        self.conn
            .execute(
                "INSERT OR IGNORE INTO loadout_integrations (loadout_id, integration_id, source)
             VALUES (?, ?, 'user')",
                params![loadout_id, integration_id],
            )
            .map_err(|e| IntegrationError::Other(format!("Failed to equip integration: {e}")))?;
        Ok(())
    }

    /// Always-on integrations (`proxy-mcp`, `party-mcp`) cannot be unequipped.
    pub fn unequip_from_loadout(
        &self,
        loadout_id: &str,
        integration_id: &str,
    ) -> Result<(), IntegrationError> {
        if let Some(integration) = self.get(integration_id)? {
            if is_always_on_integration_slug(&integration.slug) {
                return Err(IntegrationError::InvalidArgument(format!(
                    "{} is always on. You cannot unequip it from a loadout.",
                    integration.name
                )));
            }
        }
        self.conn
            .execute(
                "DELETE FROM loadout_integrations WHERE loadout_id = ? AND integration_id = ?",
                params![loadout_id, integration_id],
            )
            .map_err(|e| IntegrationError::Other(format!("Failed to unequip integration: {e}")))?;
        Ok(())
    }

    pub fn get_loadout_integrations(
        &self,
        loadout_id: &str,
    ) -> Result<Vec<Integration>, IntegrationError> {
        schema::get_loadout_integrations(self.conn, loadout_id)
    }

    pub(super) fn resolve_data_dir(&self) -> Result<PathBuf, IntegrationError> {
        let db_path: Option<String> = self
            .conn
            .query_row(
                "SELECT file FROM pragma_database_list WHERE name = 'main'",
                [],
                |row| row.get(0),
            )
            .map_err(|e| IntegrationError::Other(format!("Failed to locate proxy.db path: {e}")))?;

        let db_path = db_path
            .filter(|value| !value.trim().is_empty())
            .ok_or_else(|| IntegrationError::Other("proxy.db path is not available".to_string()))?;

        PathBuf::from(db_path)
            .parent()
            .map(|parent| parent.to_path_buf())
            .ok_or_else(|| {
                IntegrationError::Other(
                    "Failed to resolve data directory from proxy.db".to_string(),
                )
            })
    }
}

fn validate_loopback_redirect_uri(raw: &str) -> Result<String, IntegrationError> {
    let value = raw.trim();
    if value.is_empty() {
        return Err(IntegrationError::Other(
            "OAuth redirect URI is empty".to_string(),
        ));
    }

    let url = Url::parse(value)
        .map_err(|error| IntegrationError::Other(format!("Invalid OAuth redirect URI: {error}")))?;
    if url.scheme() != "http" {
        return Err(IntegrationError::Other(
            "OAuth loopback redirect URI must use http".to_string(),
        ));
    }
    let is_loopback = matches!(
        url.host_str(),
        Some("localhost" | "127.0.0.1" | "[::1]" | "::1")
    );
    if !is_loopback || url.port().is_none() {
        return Err(IntegrationError::Other(
            "OAuth loopback redirect URI must target localhost with an explicit port".to_string(),
        ));
    }

    Ok(value.to_string())
}

fn cloud_account_id(provider: &str, provider_account_id: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(provider.as_bytes());
    hasher.update(b":");
    hasher.update(provider_account_id.as_bytes());
    let digest = hex::encode(hasher.finalize());
    format!("cloud-{provider}-{}", &digest[..24])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn oauth_account_connection_rolls_back_account_grant_and_integration_writes() {
        let conn = Connection::open_in_memory().expect("open in-memory db");
        conn.execute_batch("PRAGMA foreign_keys = ON;")
            .expect("enable foreign keys");
        let manager = IntegrationManager::new(&conn);
        manager.init_schema().expect("init integration schema");
        let mail = manager
            .ensure_builtin_mail_mcp(None)
            .expect("seed mail integration");
        conn.execute(
            "UPDATE integrations SET status = 'pending', credential_key = ?1, oauth_expires_at = ?2, oauth_state = ?3 WHERE id = ?4",
            params![
                "generic-mail-credential",
                "generic-mail-expiry",
                "mail-pending-state",
                mail.id,
            ],
        )
        .expect("seed mail OAuth state");

        let account = OAuthAccountIdentity {
            provider: "google".to_string(),
            provider_account_id: "rollback-subject".to_string(),
            email: "rollback@example.com".to_string(),
            display_name: None,
            avatar_url: None,
        };
        let credential_key =
            cloud_account_credential_key(&account.provider, &account.provider_account_id);

        let error = manager
            .mark_oauth_connected_with_account(
                &mail.id,
                &credential_key,
                Some("2026-05-25T12:00:00Z"),
                Some(&account),
                &[mail.id.clone(), "missing-integration".to_string()],
                &[],
            )
            .expect_err("missing grant integration should fail");
        assert!(error.to_string().contains("cloud account grant"));

        let account_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM cloud_accounts", [], |row| row.get(0))
            .expect("count rolled-back accounts");
        let grant_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM cloud_account_grants", [], |row| {
                row.get(0)
            })
            .expect("count rolled-back grants");
        assert_eq!(account_count, 0);
        assert_eq!(grant_count, 0);

        let integration_state: (String, Option<String>, Option<String>, Option<String>) = conn
            .query_row(
                "SELECT status, credential_key, oauth_expires_at, oauth_state FROM integrations WHERE id = ?1",
                params![mail.id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .expect("load rolled-back integration");
        assert_eq!(integration_state.0, "pending");
        assert_eq!(
            integration_state.1.as_deref(),
            Some("generic-mail-credential")
        );
        assert_eq!(integration_state.2.as_deref(), Some("generic-mail-expiry"));
        assert_eq!(integration_state.3.as_deref(), Some("mail-pending-state"));
    }

    fn open_wal_connection(path: &std::path::Path) -> Connection {
        let conn = Connection::open(path).expect("open wal db");
        conn.execute_batch(
            "PRAGMA journal_mode = WAL; PRAGMA foreign_keys = ON; PRAGMA busy_timeout = 5000;",
        )
        .expect("configure wal db");
        conn
    }

    #[test]
    fn mark_oauth_connected_with_account_waits_for_concurrent_wal_writer_without_busy_snapshot() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("oauth_wal.db");
        let writer = open_wal_connection(&db_path);
        let setup_manager = IntegrationManager::new(&writer);
        setup_manager.init_schema().expect("init schema");
        let mail = setup_manager
            .ensure_builtin_mail_mcp(None)
            .expect("seed mail integration");
        writer
            .execute_batch("CREATE TABLE concurrent_probe (id INTEGER PRIMARY KEY, val TEXT);")
            .expect("create probe table");

        // Hold an active IMMEDIATE write transaction on `writer` so a DEFERRED
        // reader-then-writer on `reader_writer` would capture a stale snapshot
        // and fail with SQLITE_BUSY_SNAPSHOT when upgrading to INSERT.
        writer
            .execute_batch("BEGIN IMMEDIATE; INSERT INTO concurrent_probe (val) VALUES ('before');")
            .expect("begin concurrent writer");

        let db_path_clone = db_path.clone();
        let mail_id = mail.id.clone();
        let handle = std::thread::spawn(move || {
            let conn = open_wal_connection(&db_path_clone);
            let manager = IntegrationManager::new(&conn);
            let account = OAuthAccountIdentity {
                provider: "google".to_string(),
                provider_account_id: "wal-subject".to_string(),
                email: "wal@example.com".to_string(),
                display_name: None,
                avatar_url: None,
            };
            let credential_key =
                cloud_account_credential_key(&account.provider, &account.provider_account_id);
            manager.mark_oauth_connected_with_account(
                &mail_id,
                &credential_key,
                Some("2026-12-20T18:00:00Z"),
                Some(&account),
                std::slice::from_ref(&mail_id),
                &["https://www.googleapis.com/auth/calendar.readonly".to_string()],
            )
        });

        // Give the spawned thread time to enter its transaction before committing.
        std::thread::sleep(std::time::Duration::from_millis(120));
        writer
            .execute_batch("COMMIT;")
            .expect("commit concurrent writer");

        handle
            .join()
            .expect("join oauth worker")
            .expect("mark_oauth_connected_with_account should wait on BEGIN IMMEDIATE instead of failing with SQLITE_BUSY_SNAPSHOT");

        let accounts = setup_manager
            .get_cloud_accounts(Some("google"))
            .expect("read google accounts");
        assert_eq!(accounts.len(), 1);
        assert_eq!(accounts[0].email, "wal@example.com");
    }

    #[test]
    fn disconnect_cloud_account_waits_for_concurrent_wal_writer_without_busy_snapshot() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("disconnect_wal.db");
        let writer = open_wal_connection(&db_path);
        let setup_manager = IntegrationManager::new(&writer);
        setup_manager.init_schema().expect("init schema");
        let mail = setup_manager
            .ensure_builtin_mail_mcp(None)
            .expect("seed mail integration");
        let account = OAuthAccountIdentity {
            provider: "google".to_string(),
            provider_account_id: "disconnect-subject".to_string(),
            email: "disconnect@example.com".to_string(),
            display_name: None,
            avatar_url: None,
        };
        let credential_key =
            cloud_account_credential_key(&account.provider, &account.provider_account_id);
        setup_manager
            .mark_oauth_connected_with_account(
                &mail.id,
                &credential_key,
                Some("2026-12-20T18:00:00Z"),
                Some(&account),
                std::slice::from_ref(&mail.id),
                &[],
            )
            .expect("seed connected account");
        let account_id = setup_manager
            .get_cloud_accounts(Some("google"))
            .expect("list accounts")[0]
            .id
            .clone();
        writer
            .execute_batch("CREATE TABLE concurrent_probe (id INTEGER PRIMARY KEY, val TEXT);")
            .expect("create probe table");

        writer
            .execute_batch("BEGIN IMMEDIATE; INSERT INTO concurrent_probe (val) VALUES ('before');")
            .expect("begin concurrent writer");

        let db_path_clone = db_path.clone();
        let account_id_clone = account_id.clone();
        let handle = std::thread::spawn(move || {
            let conn = open_wal_connection(&db_path_clone);
            let manager = IntegrationManager::new(&conn);
            manager.disconnect_cloud_account(&account_id_clone)
        });

        std::thread::sleep(std::time::Duration::from_millis(120));
        writer
            .execute_batch("COMMIT;")
            .expect("commit concurrent writer");

        let returned_key = handle
            .join()
            .expect("join disconnect worker")
            .expect("disconnect_cloud_account should wait on BEGIN IMMEDIATE instead of failing with SQLITE_BUSY_SNAPSHOT");
        assert_eq!(returned_key, credential_key);
        assert!(setup_manager
            .get_cloud_accounts(Some("google"))
            .expect("list accounts after disconnect")
            .is_empty());
    }
}
