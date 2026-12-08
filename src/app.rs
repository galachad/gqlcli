//! Global options, config loading, endpoint/profile resolution and shared helpers.

use crate::client::Conn;
use crate::config::{self, Config, EndpointEntry, Target};
use crate::creds;
use crate::format::OutputFormat;
use crate::source::{self, LoadOpts, Loaded};
use anyhow::{Context, Result, bail};
use clap::Args;
use std::io::IsTerminal;
use std::path::PathBuf;
use std::time::Duration;

#[derive(Args, Clone, Debug, Default)]
#[command(next_help_heading = "Global options")]
pub struct GlobalOpts {
    /// Use a named endpoint from the config file (or a URL)
    #[arg(short = 'e', long, global = true, value_name = "NAME", env = "GQLCLI_ENDPOINT")]
    pub endpoint: Option<String>,

    /// GraphQL endpoint URL (ad hoc, no config needed)
    #[arg(long, global = true, value_name = "URL", conflicts_with = "endpoint")]
    pub url: Option<String>,

    /// Read the schema from a local SDL (.graphql) or introspection JSON file
    #[arg(long, global = true, value_name = "FILE")]
    pub schema_file: Option<PathBuf>,

    /// Extra HTTP header, e.g. 'X-Tenant: acme' (repeatable; never expanded)
    #[arg(long = "header", short = 'H', global = true, value_name = "NAME:VALUE")]
    pub headers: Vec<String>,

    /// Config file [default: ~/.config/gqlcli/endpoints.toml]
    #[arg(long, global = true, value_name = "FILE", env = "GQLCLI_CONFIG")]
    pub config: Option<PathBuf>,

    /// Output format: text (default), json, or toon
    #[arg(
        short = 'o',
        long = "output",
        global = true,
        value_enum,
        value_name = "FORMAT",
        conflicts_with = "json"
    )]
    pub output: Option<OutputFormat>,

    /// Shorthand for --output json
    #[arg(long, global = true)]
    pub json: bool,

    /// Apply a jq expression to the JSON result before rendering (built in)
    #[arg(long, global = true, value_name = "FILTER")]
    pub jq: Option<String>,

    /// Credential profile / account (separate tokens and stored headers per profile)
    #[arg(long, visible_alias = "account", global = true, value_name = "NAME", env = "GQLCLI_PROFILE")]
    pub profile: Option<String>,

    /// Never start an OAuth login or prompt; fail with a hint instead
    #[arg(long, global = true, visible_alias = "no-login")]
    pub non_interactive: bool,

    /// Seconds to wait for HTTP responses [default: 60]
    #[arg(long, global = true, value_name = "SECS")]
    pub timeout: Option<u64>,

    /// Re-fetch the schema even if a cached copy is fresh
    #[arg(long, global = true)]
    pub refresh: bool,

    /// Do not read or write the schema cache
    #[arg(long, global = true)]
    pub no_cache: bool,

    /// Extra CA certificate file (PEM, may hold several certs) for endpoints signed by an
    /// internal CA (repeatable; also $GQLCLI_CA_CERT or `ca_cert` in the endpoint config)
    #[arg(long = "ca-cert", global = true, value_name = "FILE")]
    pub ca_cert: Vec<PathBuf>,
}

pub struct App {
    pub opts: GlobalOpts,
    pub cfg: Option<Config>,
    pub cfg_path: Option<PathBuf>,
}

impl App {
    pub fn new(opts: GlobalOpts) -> Result<App> {
        let cfg_path = opts.config.clone().or_else(config::default_path);
        let cfg = match &cfg_path {
            Some(p) if p.exists() => Some(config::load(p)?),
            Some(p) if opts.config.is_some() => {
                bail!("config file {} does not exist", p.display())
            }
            _ => None,
        };
        Ok(App { opts, cfg, cfg_path })
    }

    /// `$GQLCLI_CREDENTIALS`, else `credentials` from the config, else next to the config.
    pub fn credentials_path(&self) -> Result<PathBuf> {
        if let Some(p) = std::env::var_os("GQLCLI_CREDENTIALS").filter(|v| !v.is_empty()) {
            return Ok(PathBuf::from(p));
        }
        if let Some(c) = self.cfg.as_ref().and_then(|c| c.credentials.as_deref()) {
            return Ok(config::expand_home(&config::expand_env(c)?));
        }
        if let Some(p) = &self.cfg_path {
            return Ok(p.with_file_name("credentials.toml"));
        }
        creds::default_path().context("cannot determine the credentials path; set GQLCLI_CREDENTIALS")
    }

    pub fn format(&self) -> Result<(OutputFormat, Option<String>)> {
        if self.opts.json {
            return Ok((OutputFormat::Json, self.opts.jq.clone()));
        }
        if let Some(f) = self.opts.output {
            return Ok((f, self.opts.jq.clone()));
        }
        let ep = self.selected_entry().map(|(_, e)| e);
        if let Some(s) = ep
            .and_then(|e| e.output.as_deref())
            .or_else(|| self.cfg.as_ref().and_then(|c| c.output.as_deref()))
        {
            return Ok((OutputFormat::parse_name(s)?, self.opts.jq.clone()));
        }
        Ok((OutputFormat::Text, self.opts.jq.clone()))
    }

    /// The configured endpoint selected by `-e`, the default, or the only one.
    pub fn selected_entry(&self) -> Option<(String, &EndpointEntry)> {
        if self.opts.url.is_some() {
            return None;
        }
        let cfg = self.cfg.as_ref()?;
        let name = match &self.opts.endpoint {
            Some(n) => n.clone(),
            None if self.opts.schema_file.is_some() => return None,
            None => match &cfg.default_endpoint {
                Some(d) => d.clone(),
                None if cfg.endpoints.len() == 1 => cfg.endpoints.keys().next()?.clone(),
                None => return None,
            },
        };
        cfg.endpoints.get(&name).map(|e| (name, e))
    }

    pub fn explicit_profile(&self) -> Result<Option<String>> {
        self.opts
            .profile
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(creds::normalize_profile)
            .transpose()
    }

    pub fn profile_for(&self, entry: Option<&EndpointEntry>) -> Result<String> {
        if let Some(p) = self.explicit_profile()? {
            return Ok(p);
        }
        match entry.and_then(|e| e.profile.as_deref()).map(str::trim) {
            Some(p) if !p.is_empty() => creds::normalize_profile(p),
            _ => Ok(creds::DEFAULT_PROFILE.to_string()),
        }
    }

    pub fn has_target(&self) -> bool {
        self.opts.url.is_some()
            || self.opts.schema_file.is_some()
            || self.opts.endpoint.is_some()
            || self.selected_entry().is_some()
    }

    /// Resolve the target endpoint (headers: config, then stored, then `--header`).
    pub fn target(&self, mode: config::ResolveMode) -> Result<(Target, Vec<config::ResolvedSource>)> {
        let store = creds::Store::load(&self.credentials_path()?)?;
        let cli_headers =
            self.opts.headers.iter().map(|h| config::parse_header(h)).collect::<Result<Vec<_>>>()?;
        let file_interactive = self.cfg.as_ref().and_then(|c| c.interactive);
        let file_ttl = self.cfg.as_ref().and_then(|c| c.cache_ttl.clone());

        // A URL given via -e is treated like --url.
        let adhoc_url = self.opts.url.clone().or_else(|| {
            self.opts.endpoint.clone().filter(|e| e.starts_with("http://") || e.starts_with("https://"))
        });
        let (mut target, sources) = if let Some(url) = adhoc_url {
            let profile = self.profile_for(None)?;
            (
                Target {
                    name: None,
                    url: Some(url),
                    profile,
                    interactive: file_interactive,
                    ..Default::default()
                },
                Vec::new(),
            )
        } else if let Some((name, entry)) = self.selected_entry() {
            let profile = self.profile_for(Some(entry))?;
            let empty = creds::StaticCreds::default();
            let sc = store.static_for(&name, &profile).unwrap_or(&empty);
            let lookup = config::store_header_lookup(sc);
            let none = |_: &str| None;
            let env = |k: &str| std::env::var(k).ok();
            let (mut t, sources) = entry.resolve(
                &name,
                &profile,
                file_interactive,
                config::Lookups { store_header: &lookup, store_env: &none, env: &env },
                mode,
            )?;
            if let Some(ttl) = entry.cache_ttl.clone().or(file_ttl.clone()) {
                t.cache_ttl = Some(ttl.duration()?);
            }
            (t, sources)
        } else if let Some(name) = &self.opts.endpoint {
            let defined: Vec<String> = self.cfg.iter().flat_map(|c| c.endpoints.keys().cloned()).collect();
            bail!(
                "no endpoint '{name}' in {} (defined: {})",
                self.cfg_path
                    .as_ref()
                    .map(|p| p.display().to_string())
                    .unwrap_or_else(|| "the config".into()),
                if defined.is_empty() { "none".into() } else { defined.join(", ") }
            );
        } else if self.opts.schema_file.is_some() {
            (Target { profile: self.profile_for(None)?, ..Default::default() }, Vec::new())
        } else {
            let defined: Vec<String> = self.cfg.iter().flat_map(|c| c.endpoints.keys().cloned()).collect();
            bail!(
                "no endpoint selected: use -e NAME, --url URL or --schema-file FILE{}",
                if defined.is_empty() {
                    String::new()
                } else {
                    format!(" (configured: {}; or set default_endpoint)", defined.join(", "))
                }
            );
        };
        if let Some(f) = &self.opts.schema_file {
            target.schema_file = Some(f.clone());
        }
        if target.cache_ttl.is_none() {
            if let Some(ttl) = file_ttl {
                target.cache_ttl = Some(ttl.duration()?);
            }
        }
        // Stored headers not already declared as sourced in the config.
        if let Some(key) = target.store_key() {
            if let Some(sc) = store.static_for(&key, &target.profile) {
                let stored = config::without_sourced(sc.header_pairs(), &sources, config::PairKind::Header);
                target.headers = config::merge_pairs(target.headers, stored, true);
            }
        }
        target.headers = config::merge_pairs(target.headers, cli_headers, true);
        crate::tls::set_endpoint_ca_certs(target.ca_cert.clone());
        Ok((target, sources))
    }

    pub fn interactive(&self, cfg: Option<bool>) -> bool {
        config::resolve_interactive(
            self.opts.non_interactive,
            std::env::var("GQLCLI_INTERACTIVE").ok().as_deref(),
            cfg,
            std::io::stdin().is_terminal() && std::io::stderr().is_terminal(),
        )
    }

    pub fn timeout(&self, target: &Target) -> Duration {
        Duration::from_secs(self.opts.timeout.or(target.timeout).unwrap_or(60))
    }

    pub fn login_hint(&self, t: &Target) -> String {
        let mut s = String::from("gqlcli");
        match (&t.name, &t.url) {
            (Some(n), _) => s.push_str(&format!(" -e {n}")),
            (None, Some(u)) => s.push_str(&format!(" --url {u}")),
            _ => {}
        }
        if !creds::is_default_profile(&t.profile) {
            s.push_str(&format!(" --profile {}", t.profile));
        }
        s.push_str(" auth login");
        s
    }

    pub fn conn(&self) -> Result<Conn> {
        let (target, _) = self.target(config::ResolveMode::Strict)?;
        self.conn_for(target)
    }

    pub fn conn_for(&self, target: Target) -> Result<Conn> {
        Ok(Conn {
            store_path: self.credentials_path()?,
            interactive: self.interactive(target.interactive),
            timeout: self.timeout(&target),
            login_hint: self.login_hint(&target),
            target,
        })
    }

    pub fn load_opts(&self, conn: &Conn) -> LoadOpts {
        LoadOpts {
            refresh: self.opts.refresh,
            no_cache: self.opts.no_cache,
            ttl: conn.target.cache_ttl.unwrap_or(crate::cache::DEFAULT_TTL),
        }
    }

    pub async fn schema(&self) -> Result<(Conn, Loaded)> {
        let conn = self.conn()?;
        let lo = self.load_opts(&conn);
        let loaded = source::load(&conn, &lo).await?;
        Ok((conn, loaded))
    }
}
