# gqlcli

Explore GraphQL endpoints from the command line. **Built for agents:** instead of pasting a
200 KB schema into a context window, `gqlcli` lets you (or an LLM agent) ask small, precise
questions: *what is this API about, where is `Order`, how do I get from `Query` to `Price`,
is `repository.issues.nodes.author<User>.login` a valid path, is this operation valid?*

- **Schema sources**: introspection over HTTP (with a fallback for older servers), local SDL
  or introspection JSON files; cached per endpoint and profile.
- **Compact output**: minified SDL notation (one line per type, legend included), text, JSON,
  [TOON](https://github.com/toon-format/toon), and a built-in `--jq`.
- **Schema slicing**: exclude types / kinds / fields, keep one root operation, the neighborhood
  of a type, or what is reachable from a type, with cleanup so the result stays valid SDL.
- **Type graph**: neighbors, shortest and k-shortest paths with ready-to-fill query skeletons,
  relations between two types, field-path checks with suggestions, DOT / Mermaid / JSON export.
- **Operations**: local validation with locations, query execution with typed `--var`s;
  mutations are blocked unless explicitly allowed.
- **Metadata search**: plug in extra HTTP endpoints (catalog lookups, ID search, enum-like data
  that lives outside the schema).
- **Visualization**: one self-contained HTML file, in the spirit of GraphQL Voyager.
- **Auth**: write-only stored credentials, store-then-env header sources, OAuth 2 (discovery,
  dynamic client registration, PKCE loopback, device flow, refresh, step-up), profiles/accounts.

It is a plain GraphQL tool: it talks to any spec-compliant endpoint and does not use or need
any vendor platform, registry or API key.

## Install

```sh
# prebuilt binary + agent skill (Claude Code, Codex, Cursor, Gemini CLI, OpenCode, Copilot, ~/.agents)
curl -fsSL https://raw.githubusercontent.com/galachad/gqlcli/main/install.sh | sh -s -- --with-binary

# or from source (Rust 1.85+)
cargo install --git https://github.com/galachad/gqlcli
```

Release archives for Linux (glibc and static musl, x86_64 and aarch64), macOS (arm64, x86_64,
universal) and Windows (x86_64, arm64) are on the
[releases page](https://github.com/galachad/gqlcli/releases), each with a `.sha256` file and a
combined `SHA256SUMS`.

`install.sh` options: `--agent NAME` (repeatable; `all`), `--project`, `--copy`,
`--with-binary`, `--uninstall`, `--dry-run`.

## Quick start

```sh
U=https://countries.trevorblades.com/

gqlcli --url $U schema stats
gqlcli --url $U schema show --minify
gqlcli --url $U search language
gqlcli --url $U graph path Query Language
gqlcli --url $U graph check 'country.continent.countries.languages.name'
gqlcli --url $U query 'query($c: ID!) { country(code: $c) { name capital } }' --var c=CH --data-only --json
gqlcli --url $U viz -O countries.html
```

A full transcript against that public endpoint is in [`docs/smoke-test.txt`](docs/smoke-test.txt)
(regenerate with `scripts/smoke-public.sh`).

## Commands

| Command | What it does |
|---|---|
| `schema fetch` | Introspect (or re-read) and cache the schema |
| `schema show [-m] [shaping]` | Print SDL or minified notation; `-O` writes a file |
| `schema validate` | Report schema problems (exit 1 if invalid) |
| `schema stats` | Counts per kind, roots, SDL vs. minified size |
| `types` | List types (`--kind`, `--filter`) |
| `search <terms...>` | Scored search over type names, fields, enum values, descriptions; each hit with its path from the root |
| `type <Name>` | One type as SDL or minified, with implementations / members, referenced-by and a root path |
| `enum values <Enum>` / `enum search <text>` | Enum values, or values matching across all enums |
| `graph neighbors <Type>` | Incoming / outgoing edges, optionally several hops |
| `graph path <From> <To>` | Shortest path (or `-k N` paths) with a query skeleton |
| `graph relation <A> <B>` | Direct edges both ways and shortest paths |
| `graph check <path>` | Validate a field path such as `search<Product>.price.amount` |
| `graph export` | JSON, Graphviz DOT or Mermaid |
| `validate <op>` | Validate an operation (inline, file or `-`) |
| `query <op>` (alias `execute`) | Validate and run; `--var`, `--variables`, `--operation`, `--data-only`, `--allow-mutations` |
| `meta list` / `meta search <text>` | Configured metadata sources |
| `viz` (alias `visualize`) | Self-contained HTML visualization |
| `auth login / status / logout` | OAuth 2 sign-in per endpoint and profile |
| `creds set-header / set-bearer / list / unset-header / rm` | Write-only stored headers |
| `cache status / clear` | Cached schemas |
| `endpoints` | Configured endpoints |
| `doctor` | Diagnose config, credentials, auth, connectivity, cache, schema, metadata |

Global flags: `--url`, `-e/--endpoint`, `--schema-file`, `-H`, `--config`, `-o text|json|toon`,
`--json`, `--jq`, `--profile/--account`, `--non-interactive/--no-login`, `--timeout`,
`--refresh`, `--no-cache`. Every command supports `-o json` for machine-readable output.

### Shaping flags

Available on `schema show`, `types`, `graph export` and `viz`:

| Flag | Effect |
|---|---|
| `--include-type P` | Keep only matching types (scalars stay) |
| `--exclude-type P` | Remove matching types, then everything only they made usable |
| `--exclude-kind K` | Remove a kind: `scalar object interface union enum input directive` |
| `--exclude-field T.f` | Remove fields by `Type.field` glob, e.g. `'*.internal*'` |
| `--root query` | Keep only these root operations and what they reach |
| `--reachable-from T` | Keep only what is reachable from these types |
| `--prune` | Drop types not reachable from the roots |
| `--around T --depth N` | Reading view: types within N hops (show only) |
| `--no-descriptions` / `--no-deprecated` / `--no-directives` | Strip noise |

Patterns are globs or `/regex/`, repeatable or comma-separated.

## Minified notation

Inspired by the compact schema format of Apollo's MCP server, extended so that the output
round-trips everything an agent needs to write correct operations:

```
# T=type,I=input,E=enum,U=union,F=interface,S=scalar,R=roots;s=String,i=Int,f=Float,b=Boolean,d=ID;!=non-null,[]=list,<>=implements,=x default,@D=deprecated,"..."=description
R:query=Query,mutation=Mutation
E:OrderStatus:PENDING,PAID,SHIPPED,DELIVERED,CANCELLED@D("Use REFUNDED"),REFUNDED
T:Query:"Look up a customer."customer(id:d!):Customer,products(first:i=10,after:s,filter:ProductFilter):ProductConnection!
T:Product<Node>:id:d!,sku:s!,price:Price!,reviews(first:i=5):[Review!]!,stock:i!@D("Use inventory")
I:ProductFilter:categoryId:d,minPrice:Money,inStock:b=true
U:SearchResult:Product,Customer,Category
```

On the e-commerce fixture this is ~30% smaller than SDL (~38% without descriptions), and
slicing usually matters more than notation.

## Graph model

- **Nodes** are named types. **Edges**: `field` (object/interface field to its named type),
  `member` (union to member), `implementation` (interface to implementing type),
  `argument`, `input_field`, `implements`.
- Paths follow *selection edges* (fields plus `... on` narrowing) by default, because those
  are what a query can actually traverse. `--via-args` adds arguments and input fields (to reach
  input types), `--via-interfaces` adds `implements`.
- Shortest path: BFS. `-k N`: N shortest simple paths (iterative deepening), shortest first.
- Each path yields a selection skeleton; required arguments become operation variables with
  their declared types, e.g.
  `query($owner: String!, $name: String!) { repository(owner: $owner, name: $name) { issues { nodes { comments { nodes { id } } } } } }`.
- `graph check` walks a dotted path; `field<Type>` narrows an interface or union; an unknown
  field gets a "did you mean" suggestion.

## Visualization

![gqlcli viz](docs/viz.png)

`gqlcli viz -O schema.html` writes a single HTML file with the model embedded as JSON and a
small vanilla-JS renderer (no CDN, works offline, safe to attach to a ticket):

- layered layout from a root type (BFS columns, barycenter ordering), curved field edges
- pan / zoom / fit, search, depth slider, hide scalars and enums, collapse Relay connections
- details panel with fields, arguments, defaults, implementations, referenced-by
- path highlighting (`--highlight Type` or the input box), SVG download

Shaping flags apply, so `gqlcli viz --root query --exclude-type 'Internal*'` draws exactly the
slice you care about.

## Configuration

`~/.config/gqlcli/endpoints.toml` (or `--config` / `$GQLCLI_CONFIG`):

```toml
default_endpoint = "shop"
output = "text"          # default output format
cache_ttl = "24h"        # "0" disables the cache
# interactive = false    # never start an OAuth login on demand
# credentials = "~/.config/gqlcli/credentials.toml"

[endpoints.shop]
url = "https://api.example.com/graphql"
headers = { "X-Tenant" = "acme", Authorization = { env = "SHOP_TOKEN", format = "Bearer {}" } }
timeout = 30
allow_mutations = false
profile = "work"         # default profile for this endpoint

[endpoints.shop.profiles.staging]
url = "https://staging.example.com/graphql"
headers = { Authorization = { credential = "Authorization", env = "STAGING_TOKEN" } }

[endpoints.shop.metadata.catalog]
url = "https://api.example.com/search?q={query}&limit={limit}"
use_endpoint_auth = true
jq = ".results"
description = "Product catalog lookup (ids, SKUs)"

[endpoints.shop.metadata.ids]
url = "https://lookup.example.com/find"
method = "POST"
body = '{"text": "{query}", "max": {limit}}'
headers = { "X-Api-Key" = { env = "LOOKUP_KEY" } }

[endpoints.github]
url = "https://api.github.com/graphql"
headers = { Authorization = { env = "GITHUB_TOKEN", format = "Bearer {}" } }

[endpoints.local]
schema = "./schema.graphql"   # offline exploration from SDL or introspection JSON
```

`${VAR}` and `$(command)` are expanded in config values only, never in CLI arguments.
Header values can be literals or *sources*: `{ credential, env, format, default, required }`,
resolved from the credentials store first, then the environment.

## TLS and internal CAs

Every HTTPS client (queries, introspection, metadata sources, OAuth discovery/token/revocation)
trusts:

1. the bundled Mozilla (webpki) root list,
2. the OS trust store: on Linux the platform certificate files, honouring `SSL_CERT_FILE` and
   `SSL_CERT_DIR`; on macOS the keychain; on Windows the certificate store,
3. extra CA files you name.

If the OS store cannot be loaded, gqlcli warns and keeps the bundled roots.

For an endpoint whose certificate is signed by an internal/corporate CA, add that CA (PEM, a
bundle with several certificates is fine) in any of these ways:

```sh
gqlcli --ca-cert /etc/corp/root-ca.pem --url https://gdsr.example.com/graphql schema fetch
gqlcli --ca-cert ca1.pem --ca-cert ca2.pem ...        # repeatable
GQLCLI_CA_CERT=/etc/corp/root-ca.pem gqlcli ...       # platform path-list separator for several files
```

```toml
[endpoints.internal]
url = "https://gdsr.example.com/graphql"
ca_cert = "/etc/corp/root-ca.pem"          # or ["ca1.pem", "ca2.pem"]
```

All three are combined (nothing overrides another). A missing or invalid CA file is an error that
names the file. When a TLS handshake fails because the certificate is not trusted, the error ends
with a hint pointing to `--ca-cert`. `gqlcli doctor` has a `tls roots` line listing the OS store
count and each extra CA file with its certificate count.

## Credentials and OAuth

```sh
gqlcli -e shop creds set-bearer                      # hidden prompt
printf %s "$KEY" | gqlcli -e shop creds set-header X-Api-Key --stdin
gqlcli -e shop creds set-bearer --from-env SHOP_TOKEN --force
gqlcli creds list                                    # names and fingerprints, never values

gqlcli -e shop auth login                            # browser (PKCE, loopback redirect)
gqlcli -e shop auth login --device                   # headless
gqlcli -e shop --profile work auth login
gqlcli auth status
gqlcli -e shop auth logout                           # revokes when supported
```

- Values passed on the command line (`--value`) are refused; stored values are write-only.
- `credentials.toml` is written atomically with mode 0600 and lives next to the config
  (`$GQLCLI_CREDENTIALS` to move it).
- OAuth follows RFC 9728 (protected resource metadata, from the `WWW-Authenticate` challenge or
  well-known URLs), RFC 8414, RFC 7591 dynamic client registration, PKCE S256, RFC 8707
  resource indicators, refresh-token rotation and `insufficient_scope` step-up. Configure
  `oauth = { client_id, client_secret, scopes, auth_server, redirect_port }` for pre-registered
  clients. `--non-interactive` (or `GQLCLI_INTERACTIVE=0`) never opens a browser and prints a
  hint instead.

## Safety

- Mutations are blocked unless `--allow-mutations` or `allow_mutations = true`.
- Subscriptions are not executed.
- Credential values are never printed (status, doctor, errors and debug output show names or
  fingerprints only).

## Development

```sh
cargo build && cargo build --examples
cargo test                     # unit + end-to-end tests (mock GraphQL server, mock OAuth server)
cargo run --example mock_server -- [schema.graphql]   # local GraphQL server on a random port
scripts/smoke-public.sh        # transcript against countries.trevorblades.com
scripts/test-install.sh        # install.sh in throwaway HOMEs
```

The mock server (`examples/mock_server.rs`) executes queries with apollo-compiler's resolver
API over the e-commerce fixture (`tests/fixtures/ecommerce.graphql`), supports full
introspection, bearer/header auth, a legacy-introspection mode and a metadata search route.

MSRV is Rust 1.85.

## License

MIT
