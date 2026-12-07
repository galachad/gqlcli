//! Command-line definitions.

use crate::app::GlobalOpts;
use crate::graph::{Direction, EdgeKind};
use crate::shape::{self, Kind, Root, Shape};
use anyhow::Result;
use clap::{Args, Parser, Subcommand};
use std::path::PathBuf;

#[derive(Parser)]
#[command(
    name = "gqlcli",
    version,
    about = "Explore GraphQL endpoints: schema slicing, minified SDL, type graph and paths, validation, queries, and HTML visualization. Built for agents.",
    after_help = "Examples:\n  gqlcli --url https://countries.trevorblades.com/ schema show --minify\n  gqlcli -e shop search order payment\n  gqlcli -e shop type Order --depth 1\n  gqlcli -e shop graph path Query Product --all --limit 5\n  gqlcli -e shop graph check 'Query.order.lines.product.price'\n  gqlcli -e shop validate -q '{ order(id: 1) { id } }'\n  gqlcli -e shop query -q 'query($id: ID!) { order(id: $id) { id } }' --var id=1\n  gqlcli -e shop viz -O shop.html"
)]
pub struct Cli {
    #[command(flatten)]
    pub opts: GlobalOpts,
    #[command(subcommand)]
    pub command: Cmd,
}

/// Filters that cut the schema down before printing, listing, graphing or visualizing.
#[derive(Args, Clone, Debug, Default)]
pub struct ShapeArgs {
    /// Keep only matching types (glob or /regex/; repeatable or comma-separated). Scalars stay.
    #[arg(long = "include-type", value_name = "PATTERN")]
    pub include_types: Vec<String>,
    /// Remove matching types and everything that only they make usable
    #[arg(long = "exclude-type", value_name = "PATTERN")]
    pub exclude_types: Vec<String>,
    /// Remove matching fields, as Type.field globs (e.g. '*.internal*', 'User.secret')
    #[arg(long = "exclude-field", value_name = "PATTERN")]
    pub exclude_fields: Vec<String>,
    /// Remove all types of a kind (scalar, object, interface, union, enum, input, directive)
    #[arg(long = "exclude-kind", value_enum, value_name = "KIND")]
    pub exclude_kinds: Vec<Kind>,
    /// Drop descriptions
    #[arg(long)]
    pub no_descriptions: bool,
    /// Drop deprecated fields, arguments and enum values
    #[arg(long)]
    pub no_deprecated: bool,
    /// Drop custom directive definitions and applied directives (keeps @deprecated)
    #[arg(long)]
    pub no_directives: bool,
    /// Keep only these root operations and what they reach (repeatable)
    #[arg(long = "root", value_enum, value_name = "OP")]
    pub roots: Vec<Root>,
    /// Keep only types reachable from these types (repeatable)
    #[arg(long = "reachable-from", value_name = "TYPE")]
    pub reachable_from: Vec<String>,
    /// Drop types not reachable from the root operation types
    #[arg(long)]
    pub prune: bool,
}

impl ShapeArgs {
    pub fn shape(&self) -> Result<Shape> {
        Ok(Shape {
            include_types: shape::patterns(&self.include_types)?,
            exclude_types: shape::patterns(&self.exclude_types)?,
            exclude_fields: shape::patterns(&self.exclude_fields)?,
            exclude_kinds: self.exclude_kinds.clone(),
            no_descriptions: self.no_descriptions,
            no_deprecated: self.no_deprecated,
            no_directives: self.no_directives,
            roots: self.roots.clone(),
            reachable_from: self.reachable_from.clone(),
            prune_unreachable: self.prune,
            around: Vec::new(),
            depth: 0,
        })
    }
}

#[derive(Subcommand)]
pub enum Cmd {
    /// Fetch, print, validate and summarize the schema
    #[command(subcommand)]
    Schema(SchemaCmd),
    /// List types (name, kind, size, first line of description)
    Types {
        /// Only these kinds (repeatable)
        #[arg(long = "kind", short = 'k', value_enum)]
        kinds: Vec<Kind>,
        /// Only names matching this glob or /regex/
        #[arg(long, value_name = "PATTERN")]
        filter: Option<String>,
        #[command(flatten)]
        shape: ShapeArgs,
    },
    /// Search types by name, field/value names and descriptions; ranked, with root paths
    Search {
        /// Search terms (each scored separately; types matching more terms rank higher)
        #[arg(required = true)]
        terms: Vec<String>,
        /// Only these kinds (repeatable)
        #[arg(long = "kind", short = 'k', value_enum)]
        kinds: Vec<Kind>,
        /// Maximum number of hits
        #[arg(long, default_value_t = 10)]
        limit: usize,
        /// Match type names only (not field or enum value names)
        #[arg(long)]
        names_only: bool,
        /// Do not search descriptions
        #[arg(long)]
        no_descriptions: bool,
        /// Do not compute the path from the root to each hit
        #[arg(long)]
        no_paths: bool,
        /// Include each hit's definition in minified notation
        #[arg(long, short = 'm', conflicts_with = "sdl")]
        minify: bool,
        /// Include each hit's definition as SDL
        #[arg(long)]
        sdl: bool,
    },
    /// Describe one type: SDL (text) or structured JSON, with referencing fields and root path
    Type {
        name: String,
        /// Also include types up to N hops away
        #[arg(long, short = 'd', default_value_t = 0)]
        depth: usize,
        /// Minified notation instead of SDL
        #[arg(long, short = 'm')]
        minify: bool,
        /// Drop descriptions
        #[arg(long)]
        no_descriptions: bool,
    },
    /// Enum helpers
    #[command(subcommand)]
    Enum(EnumCmd),
    /// Navigate the type graph: neighbors, paths, relations, field-path checks, exports
    #[command(subcommand)]
    Graph(GraphCmd),
    /// Validate GraphQL operations against the schema (exit 1 when invalid)
    Validate {
        /// File with the operation(s); - for stdin
        file: Option<PathBuf>,
        /// The operation text
        #[arg(long, short = 'q', conflicts_with = "file")]
        query: Option<String>,
    },
    /// Execute an operation (validated first; mutations need --allow-mutations)
    #[command(visible_alias = "execute")]
    Query {
        /// File with the operation; - for stdin
        file: Option<PathBuf>,
        #[arg(long, short = 'q', conflicts_with = "file")]
        query: Option<String>,
        /// Variable as name=value, typed by the operation's variable definitions (repeatable)
        #[arg(long = "var", value_name = "NAME=VALUE")]
        vars: Vec<String>,
        /// All variables as a JSON object, @file, or - for stdin
        #[arg(long, value_name = "JSON|@FILE|-")]
        variables: Option<String>,
        /// Operation to run when the document has several
        #[arg(long, value_name = "NAME")]
        operation: Option<String>,
        /// Allow mutations (or `allow_mutations = true` in the endpoint config)
        #[arg(long)]
        allow_mutations: bool,
        /// Skip local validation against the schema
        #[arg(long)]
        no_validate: bool,
        /// Print only `data` (errors go to stderr and set exit code 1)
        #[arg(long)]
        data_only: bool,
    },
    /// Search extra metadata sources configured for the endpoint
    #[command(subcommand)]
    Meta(MetaCmd),
    /// Write an interactive, self-contained HTML visualization (Voyager-like)
    #[command(visible_alias = "visualize")]
    Viz {
        /// Output file [default: <endpoint>-schema.html]
        #[arg(long, short = 'O', value_name = "FILE")]
        out: Option<PathBuf>,
        /// Page title
        #[arg(long)]
        title: Option<String>,
        /// Start with this type as the root of the view
        #[arg(long, value_name = "TYPE")]
        focus: Option<String>,
        /// Highlight the path from the root to this type
        #[arg(long, value_name = "TYPE")]
        highlight: Option<String>,
        #[command(flatten)]
        shape: ShapeArgs,
    },
    /// OAuth sign-in for the endpoint
    #[command(subcommand)]
    Auth(AuthCmd),
    /// Write-only stored headers (API keys, bearer tokens) per endpoint and profile
    #[command(subcommand)]
    Creds(crate::credcmd::CredsCmd),
    /// Inspect or clear the schema cache
    #[command(subcommand)]
    Cache(CacheCmd),
    /// List configured endpoints
    Endpoints,
    /// Check config, credentials, connection, introspection and schema health
    Doctor,
}

#[derive(Subcommand)]
pub enum SchemaCmd {
    /// Introspect the endpoint now and refresh the cache; prints a summary
    Fetch,
    /// Print the schema (SDL or minified), optionally cut down with filters
    Show {
        /// Minified one-line-per-type notation (legend in the first line)
        #[arg(long, short = 'm')]
        minify: bool,
        /// Omit the legend comment in minified output
        #[arg(long)]
        no_legend: bool,
        /// Only types within --depth hops of this type (repeatable)
        #[arg(long, value_name = "TYPE")]
        around: Vec<String>,
        /// Hops around each --around type
        #[arg(long, short = 'd', default_value_t = 1)]
        depth: usize,
        /// Write to a file instead of stdout
        #[arg(long, short = 'O', value_name = "FILE")]
        out: Option<PathBuf>,
        #[command(flatten)]
        shape: ShapeArgs,
    },
    /// Validate SDL (a file, or the endpoint's schema); exit 1 on problems
    Validate { file: Option<PathBuf> },
    /// Counts per kind, roots, size of SDL vs. minified
    Stats,
}

#[derive(Subcommand)]
pub enum EnumCmd {
    /// Find enum values by name or description across all enums
    Search {
        query: String,
        /// Only enums matching this glob or /regex/ (repeatable)
        #[arg(long = "enum", value_name = "PATTERN")]
        enums: Vec<String>,
        /// Maximum number of values
        #[arg(long, default_value_t = 50)]
        limit: usize,
    },
    /// List the values of one enum
    Values { name: String },
}

#[derive(Subcommand)]
pub enum GraphCmd {
    /// Edges around a type
    Neighbors {
        #[arg(value_name = "TYPE")]
        name: String,
        /// Hops to walk
        #[arg(long, short = 'd', default_value_t = 1)]
        depth: usize,
        #[arg(long, value_enum, default_value_t = Direction::Out)]
        direction: Direction,
        /// Only these edge kinds (repeatable)
        #[arg(long = "edge", value_enum)]
        edges: Vec<EdgeKind>,
    },
    /// Paths between two types as field chains, with a query skeleton (shortest first)
    Path {
        from: String,
        to: String,
        /// List several paths instead of just the shortest
        #[arg(long)]
        all: bool,
        /// Number of paths to list (implies --all; default 10 with --all)
        #[arg(long, short = 'k')]
        limit: Option<usize>,
        /// Longest path (in hops) to consider
        #[arg(long, default_value_t = 8)]
        max_depth: usize,
        /// Also follow arguments and input fields (to reach input types)
        #[arg(long)]
        via_args: bool,
        /// Also follow `implements` (object -> interface) edges
        #[arg(long)]
        via_interfaces: bool,
        /// Ignore deprecated fields
        #[arg(long)]
        skip_deprecated: bool,
        /// Do not pass through these types (repeatable)
        #[arg(long, value_name = "TYPE")]
        avoid: Vec<String>,
    },
    /// How two types relate: direct edges both ways and shortest paths
    Relation { a: String, b: String },
    /// Check a field path such as User.orders.items.product or search<Product>.price
    Check { path: String },
    /// Export the graph as JSON, Graphviz DOT or Mermaid
    Export {
        #[arg(long, value_enum, default_value_t = ExportFormat::Json)]
        format: ExportFormat,
        /// Include argument, input-field and implements edges
        #[arg(long)]
        with_args: bool,
        /// Write to a file instead of stdout
        #[arg(long, short = 'O', value_name = "FILE")]
        out: Option<PathBuf>,
        #[command(flatten)]
        shape: ShapeArgs,
    },
}

#[derive(Clone, Copy, Debug, clap::ValueEnum)]
pub enum ExportFormat {
    Json,
    Dot,
    Mermaid,
}

#[derive(Subcommand)]
pub enum MetaCmd {
    /// List metadata sources of the endpoint
    List,
    /// Search metadata sources (all of them, or those picked with --source)
    Search {
        query: String,
        /// Only this source (repeatable). One source prints one result object; several print a list
        #[arg(long, short = 's', value_name = "NAME")]
        source: Vec<String>,
        /// Maximum results per source
        #[arg(long, default_value_t = 20)]
        limit: usize,
    },
}

#[derive(Subcommand)]
pub enum AuthCmd {
    /// Sign in via OAuth (opens a browser; --device on headless machines)
    Login {
        #[arg(long)]
        device: bool,
        /// Extra scope to request (repeatable)
        #[arg(long = "scope", value_name = "SCOPE")]
        scopes: Vec<String>,
    },
    /// Show sign-in state and stored header names (never values)
    Status,
    /// Revoke (when supported) and forget stored tokens
    Logout {
        /// Every stored sign-in (or, with --profile, that profile everywhere)
        #[arg(long)]
        all: bool,
    },
}

#[derive(Subcommand)]
pub enum CacheCmd {
    /// List cached schemas
    Status,
    /// Remove cached schemas (the selected endpoint, or all with --all)
    Clear {
        /// Remove every cached schema
        #[arg(long)]
        all: bool,
    },
}
