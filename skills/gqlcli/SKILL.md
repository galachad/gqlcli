---
name: gqlcli
description: Explore GraphQL endpoints and schemas from the command line with gqlcli. Fetch and cache a schema by introspection (or read an SDL / introspection JSON file), print it as compact minified SDL, slice it (exclude types/kinds/fields, keep one root, around a type, reachable sets), search types/fields/enum values, walk the type graph (neighbors, shortest paths with query skeletons, relations, field-path checks), validate operations locally, run queries (mutations blocked by default), search extra metadata endpoints, render a Voyager-style HTML visualization, and handle auth (stored write-only headers, OAuth with PKCE/device flow, profiles). Use when an agent needs to understand or query a GraphQL API without dumping the whole schema into context.
license: MIT
compatibility: Requires the gqlcli CLI (cargo install --git https://github.com/galachad/gqlcli, or install.sh --with-binary).
---

# gqlcli

Explore a GraphQL API in small, precise steps instead of reading the full schema. The binary must be on `PATH` (`gqlcli --version`). If it is missing, tell the user to run `cargo install --git https://github.com/galachad/gqlcli` or the installer with `--with-binary`.

## Pick a source (global flags)

| Flag | Meaning |
|------|---------|
| `--url <URL>` | Ad hoc endpoint (introspection over HTTP POST) |
| `-e/--endpoint <NAME>` | Named endpoint from `~/.config/gqlcli/endpoints.toml` (or `$GQLCLI_ENDPOINT`) |
| `--schema-file <FILE>` | Local SDL (`.graphql`) or introspection JSON; no network |

Other global flags: `-H 'Name: value'` (extra header, repeatable), `-o text|json|toon`, `--json`, `--jq <expr>` (built-in jq over the JSON result), `--profile/--account NAME`, `--non-interactive` (alias `--no-login`), `--timeout SECS`, `--refresh` (re-introspect), `--no-cache`.

Schemas are cached for 24h per endpoint and profile (`cache_ttl` in config; `gqlcli cache status|clear`).

## Recommended workflow

```sh
gqlcli --url $URL schema stats                       # size, roots, kinds: decide how much to read
gqlcli --url $URL search order status                # find types by name / field / enum value / description
gqlcli --url $URL type Order                         # one type as SDL + how to reach it from Query
gqlcli --url $URL graph path Query Price             # how to get there, with a query skeleton
gqlcli --url $URL validate 'query { ... }'           # check before sending
gqlcli --url $URL query 'query($id: ID!) { order(id: $id) { status } }' --var id=42 --data-only --json
```

Only dump the whole schema for small APIs; otherwise slice it (below).

## Schema output and slicing

```sh
gqlcli schema show                      # SDL
gqlcli schema show --minify             # one line per type, legend on the first line
gqlcli schema show -m --no-descriptions --no-deprecated --root query
gqlcli schema show -m --around Order --depth 1      # neighborhood of a type
gqlcli schema show -m --include-type 'Order*,Price' # keep only matching types (scalars stay)
gqlcli schema show --exclude-type 'Internal*' --exclude-kind input --exclude-field '*.secret*'
gqlcli schema show --reachable-from Customer --prune -O slice.graphql
gqlcli schema validate                  # schema problems (exit 1 if invalid)
```

Patterns are globs (`User*`, `*Connection`) or `/regex/`; repeat the flag or comma-separate. Removing a type also removes fields/arguments that need it and anything left unusable (fixpoint cleanup), so the result is still valid SDL. The same shaping flags work on `types`, `graph export` and `viz`.

Minified notation (legend is printed as the first line):
`T`=type `I`=input `E`=enum `U`=union `F`=interface `S`=scalar `R`=roots; `s`=String `i`=Int `f`=Float `b`=Boolean `d`=ID; `!` non-null, `[]` list, `<A,B>` implements, `=x` default, `@D` deprecated, `"..."` description. Example: `T:Product<Node>:id:d!,reviews(first:i=5):[Review!]!`.

## Exploring

```sh
gqlcli types [--kind object|input|enum|...] [--filter 'Order*']
gqlcli search <terms...> [--kind ...] [--names-only] [-m|--sdl]   # scored hits + root path
gqlcli type <Name> [-m] [-d 1]          # SDL, implementations/members, referenced-by, path from root
gqlcli enum values <Enum>
gqlcli enum search <text> [--enum 'Order*']
```

## Type graph

Nodes are named types; edges are fields (plus `... on` narrowing for interfaces/unions; `--via-args` adds argument/input edges, `--via-interfaces` adds implements).

```sh
gqlcli graph neighbors Order [--direction in|out|both] [-d 2]
gqlcli graph path Query Commit [-k 3] [--avoid Node] [--skip-deprecated] [--max-depth 8]
gqlcli graph relation Repository Issue           # direct edges both ways + shortest paths
gqlcli graph check 'repository.issues.nodes.author<User>.login'   # validate a field path
gqlcli graph export --format json|dot|mermaid [-O file]
```

`graph path` prints each path and a selection skeleton with required arguments as variables, e.g. `query($owner: String!, $name: String!) { repository(owner: $owner, name: $name) { ... } }`. `graph check` starts at `Query` unless the first segment is a type; `field<Type>` narrows an interface/union. Exit code 1 when invalid, with a suggestion.

## Operations

```sh
gqlcli validate 'query { ... }' | file.graphql | -      # local validation, exit 1 on errors
gqlcli query 'query { ... }' [--var name=value]... [--variables '{"a":1}'|@vars.json|-] [--operation Name]
gqlcli query file.graphql --data-only --json --jq '.items | length'
```

- Operations are validated locally first (`--no-validate` to skip, e.g. when introspection is disabled).
- `--var` values are typed by the operation's variable definitions (`Int`, `Boolean`, lists/objects as JSON).
- **Mutations are refused** unless `--allow-mutations` (or `allow_mutations = true` on the endpoint). Ask the user before enabling them.
- Subscriptions are not supported. GraphQL `errors` in a response set exit code 1.

## Extra metadata sources

Some APIs need lookups outside the schema (IDs, catalog entries, enum-like data from a REST service). Configure them per endpoint and search with:

```sh
gqlcli -e shop meta list
gqlcli -e shop meta search "desk lamp" [-s catalog] [--limit 20]
```

## Visualization

```sh
gqlcli viz -O schema.html [--focus Order] [--highlight Price] [shaping flags]
```

Writes one self-contained HTML file (no external assets): layered graph from a root, pan/zoom, search, details panel, depth slider, Relay connection collapsing, path highlighting, SVG download. Give the file to the user; do not try to read it back.

## Auth

Never put secrets on the command line. Prefer, in order:

1. Stored, write-only credentials (values are never printed again):
   ```sh
   gqlcli -e shop creds set-bearer              # hidden prompt
   printf %s "$TOKEN" | gqlcli -e shop creds set-header X-Api-Key --stdin
   gqlcli -e shop creds set-bearer --from-env SHOP_TOKEN [--force]
   gqlcli creds list                             # names + fingerprints only
   gqlcli -e shop creds unset-header Authorization
   ```
2. Config sources that read the store, then the environment:
   `headers = { Authorization = { env = "SHOP_TOKEN", format = "Bearer {}" } }`
3. OAuth 2 (servers that answer 401 with resource metadata): `gqlcli -e shop auth login [--device] [--scope x]`, `auth status`, `auth logout`. Discovery, dynamic client registration, PKCE and refresh are automatic. In non-interactive runs (`--non-interactive`, `GQLCLI_INTERACTIVE=0`) gqlcli prints a hint instead of opening a browser; relay that hint to the user.

Profiles (`--profile work`) keep separate tokens and stored headers per account.

## TLS / internal CAs

gqlcli trusts the bundled Mozilla roots **and** the OS trust store (Linux also honours `SSL_CERT_FILE` / `SSL_CERT_DIR`; macOS keychain; Windows store). For endpoints signed by an internal/corporate CA:

```sh
gqlcli --ca-cert /path/corp-ca.pem --url https://internal/graphql schema fetch
GQLCLI_CA_CERT=/path/corp-ca.pem gqlcli ...
```

or per endpoint in `endpoints.toml`: `ca_cert = "/path/corp-ca.pem"` (or a list). These are combined.
An `unknownissuer` / "invalid peer certificate" error means the CA is missing: ask the user for the
internal CA file. `gqlcli doctor` shows a `tls roots` check.

## Config (`~/.config/gqlcli/endpoints.toml`)

```toml
default_endpoint = "shop"
cache_ttl = "24h"

[endpoints.shop]
url = "https://api.example.com/graphql"
headers = { "X-Tenant" = "acme", Authorization = { env = "SHOP_TOKEN", format = "Bearer {}" } }
timeout = 30
allow_mutations = false

[endpoints.shop.metadata.catalog]
url = "https://api.example.com/search?q={query}&limit={limit}"
use_endpoint_auth = true
jq = ".results"
description = "Product catalog lookup (ids, SKUs)"

[endpoints.local]
schema = "./schema.graphql"     # offline exploration from a file
```

`${VAR}` and `$(command)` are expanded in config values only (never in `-H` or other CLI input).

## Diagnose

`gqlcli doctor` (config, credentials file permissions, endpoint, auth, connectivity, cache, schema validity, metadata sources; exit 1 on failures). `gqlcli endpoints` lists configured endpoints.
