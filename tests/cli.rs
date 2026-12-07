//! End-to-end tests: the real `gqlcli` binary against fixture schemas (offline) and the
//! `mock_server` example (a GraphQL server built on apollo-compiler's resolver API).

use serde_json::Value;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};

static DIR_ID: AtomicU32 = AtomicU32::new(0);

fn fixture(name: &str) -> String {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures").join(name).display().to_string()
}

/// An isolated HOME/config/cache/credentials sandbox.
struct Env {
    dir: PathBuf,
}

impl Env {
    fn new() -> Env {
        let dir = std::env::temp_dir().join(format!(
            "gqlcli-e2e-{}-{}",
            std::process::id(),
            DIR_ID.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("xdg/gqlcli")).unwrap();
        Env { dir }
    }
    fn cfg(&self) -> PathBuf {
        self.dir.join("xdg/gqlcli/endpoints.toml")
    }
    fn write_cfg(&self, text: &str) {
        std::fs::write(self.cfg(), text).unwrap();
    }
    fn cmd(&self, args: &[&str]) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_gqlcli"));
        c.args(args)
            .env("HOME", &self.dir)
            .env("USERPROFILE", &self.dir)
            .env("XDG_CONFIG_HOME", self.dir.join("xdg"))
            .env("GQLCLI_CONFIG", self.cfg())
            .env("GQLCLI_CREDENTIALS", self.dir.join("credentials.toml"))
            .env("GQLCLI_CACHE_DIR", self.dir.join("cache"))
            .env("GQLCLI_INTERACTIVE", "0")
            .env_remove("GQLCLI_ENDPOINT")
            .env_remove("GQLCLI_PROFILE")
            .env_remove("BROWSER");
        c
    }
    fn run(&self, args: &[&str]) -> Output {
        if !self.cfg().exists() {
            self.write_cfg("");
        }
        self.cmd(args).output().unwrap()
    }
    fn run_stdin(&self, args: &[&str], input: &str) -> Output {
        use std::io::Write;
        if !self.cfg().exists() {
            self.write_cfg("");
        }
        let mut c = self
            .cmd(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        c.stdin.take().unwrap().write_all(input.as_bytes()).unwrap();
        c.wait_with_output().unwrap()
    }
}

fn out(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).to_string()
}
fn err(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).to_string()
}
#[track_caller]
fn ok(o: &Output) -> String {
    assert!(o.status.success(), "exit {:?}\nstdout: {}\nstderr: {}", o.status.code(), out(o), err(o));
    out(o)
}
#[track_caller]
fn json(o: &Output) -> Value {
    serde_json::from_str(&ok(o)).unwrap_or_else(|e| panic!("not JSON ({e}): {}", out(o)))
}

/// Offline: run against a fixture schema file.
fn ec(e: &Env, args: &[&str]) -> Output {
    let f = fixture("ecommerce.graphql");
    let mut a = vec!["--schema-file", f.as_str()];
    a.extend_from_slice(args);
    e.run(&a)
}
fn gh(e: &Env, args: &[&str]) -> Output {
    let f = fixture("github-like.graphql");
    let mut a = vec!["--schema-file", f.as_str()];
    a.extend_from_slice(args);
    e.run(&a)
}

struct Server {
    child: Child,
    url: String,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn server(env: &[(&str, &str)]) -> Server {
    let bin = PathBuf::from(env!("CARGO_BIN_EXE_gqlcli"));
    let exe =
        bin.parent().unwrap().join("examples").join(format!("mock_server{}", std::env::consts::EXE_SUFFIX));
    assert!(exe.exists(), "mock server example not built at {}", exe.display());
    let mut c = Command::new(exe);
    c.stdout(Stdio::piped()).stderr(Stdio::null());
    for (k, v) in env {
        c.env(k, v);
    }
    let mut child = c.spawn().unwrap();
    let mut line = String::new();
    BufReader::new(child.stdout.take().unwrap()).read_line(&mut line).unwrap();
    Server { child, url: line.trim().to_string() }
}

// ---------------------------------------------------------------------------
// offline: schema files
// ---------------------------------------------------------------------------

#[test]
fn version_and_help() {
    let e = Env::new();
    assert!(ok(&e.run(&["--version"])).starts_with("gqlcli "));
    let h = ok(&e.run(&["--help"]));
    for c in ["schema", "search", "graph", "query", "viz", "auth", "creds", "meta", "doctor"] {
        assert!(h.contains(c), "{c} missing from help");
    }
}

#[test]
fn schema_validate_and_stats() {
    let e = Env::new();
    assert!(ok(&ec(&e, &["schema", "validate"])).contains("valid"));
    let v = json(&ec(&e, &["schema", "stats", "--json"]));
    assert_eq!(v["types"], 27);
    assert_eq!(v["roots"]["mutation"], "Mutation");
    let b = fixture("broken.graphql");
    let o = e.run(&["--schema-file", &b, "schema", "validate"]);
    assert_eq!(o.status.code(), Some(1), "{}", out(&o));
    let text = out(&o) + &err(&o);
    assert!(text.contains("Missing") && text.contains("name"), "{text}");
    // an invalid schema still loads for exploration
    assert!(ok(&e.run(&["--schema-file", &b, "type", "User"])).contains("type User"));
}

#[test]
fn minified_notation_and_shaping() {
    let e = Env::new();
    let m = ok(&ec(&e, &["schema", "show", "--minify"]));
    let first = m.lines().next().unwrap();
    assert!(first.starts_with("# T=type"), "legend first: {first}");
    assert!(m.contains("T:Product<Node>:id:d!,sku:s!"), "{m}");
    assert!(m.contains("E:OrderStatus:PENDING"), "{m}");
    assert!(m.contains("U:SearchResult:Product|Customer|Category") || m.contains("U:SearchResult"), "{m}");
    assert!(m.contains("products(first:i=10"), "defaults are kept: {m}");
    let full = ok(&ec(&e, &["schema", "show"]));
    assert!(m.len() < full.len());

    let no_legend = ok(&ec(&e, &["schema", "show", "-m", "--no-legend", "--no-descriptions"]));
    assert!(!no_legend.contains("# T=") && !no_legend.contains("\"Anything"), "{no_legend}");

    // exclude a type: fields that return it disappear, and types only it used are cleaned up
    let s = ok(&ec(&e, &["schema", "show", "--exclude-type", "Review"]));
    assert!(!s.contains("type Review") && !s.contains("reviews("), "{s}");
    // exclude a kind
    let s = ok(&ec(&e, &["schema", "show", "--exclude-kind", "input"]));
    assert!(!s.contains("input ProductFilter") && !s.contains("filter:"), "{s}");
    assert!(!s.contains("addToCart"), "fields needing a removed input are dropped: {s}");
    // exclude fields by glob
    let s = ok(&ec(&e, &["schema", "show", "--exclude-field", "Customer.email"]));
    assert!(!s.contains("email"), "{s}");
    // query root only
    let s = ok(&ec(&e, &["schema", "show", "--root", "query"]));
    assert!(!s.contains("type Mutation") && !s.contains("AddToCartInput"), "{s}");
    // deprecated
    let s = ok(&ec(&e, &["schema", "show", "--no-deprecated"]));
    assert!(!s.contains("stock") && !s.contains("CANCELLED"), "{s}");
    // include only some types (scalars stay)
    let s = ok(&ec(&e, &["schema", "show", "-m", "--include-type", "Order*,Price"]));
    assert!(s.contains("T:Order:") && s.contains("T:Price:") && !s.contains("T:Product<"), "{s}");
    // around a type
    let s = ok(&ec(&e, &["schema", "show", "-m", "--around", "Cart", "--depth", "1"]));
    assert!(s.contains("T:Cart<") && s.contains("T:CartItem:") && !s.contains("T:Review<"), "{s}");
    // reachable-from
    let s = ok(&ec(&e, &["types", "--reachable-from", "Price", "--json", "--jq", "[.[].name]"]));
    assert!(s.contains("Price") && s.contains("Currency") && !s.contains("Order"), "{s}");
}

#[test]
fn shaped_schema_round_trips_as_valid_sdl() {
    let e = Env::new();
    let o = e.dir.join("shaped.graphql");
    ok(&ec(
        &e,
        &["schema", "show", "--exclude-type", "Review", "--exclude-kind", "input", "-O", o.to_str().unwrap()],
    ));
    let v = e.run(&["--schema-file", o.to_str().unwrap(), "schema", "validate"]);
    ok(&v);
}

#[test]
fn types_search_type_and_enums() {
    let e = Env::new();
    let t = ok(&ec(&e, &["types", "--kind", "enum"]));
    assert!(t.contains("OrderStatus") && t.contains("Currency") && !t.contains("Product"), "{t}");

    let v = json(&ec(&e, &["search", "price", "--json"]));
    assert_eq!(v[0]["name"], "Price");
    assert!(v[0]["path"].as_str().unwrap_or("").starts_with("Query."), "{v}");
    let s = ok(&ec(&e, &["search", "warehouse", "-m"]));
    assert!(s.contains("Inventory") && s.contains("T:Inventory:"), "{s}");
    // fuzzy match on a typo
    let s = ok(&ec(&e, &["search", "Prodcut"]));
    assert!(s.contains("Product"), "{s}");

    let s = ok(&ec(&e, &["type", "Order"]));
    assert!(s.contains("type Order implements Node & Timestamped"), "{s}");
    assert!(s.contains("Query.order"), "reach path: {s}");
    let v = json(&ec(&e, &["type", "Node", "--json"]));
    let imps = v["implementations"].to_string();
    assert!(imps.contains("Product") && imps.contains("Customer"), "{v}");
    let s = ok(&ec(&e, &["type", "Cart", "-m", "-d", "1"]));
    assert!(s.contains("T:Cart<") && s.contains("T:CartItem:"), "{s}");
    // unknown type: suggestion
    let o = ec(&e, &["type", "Prodct"]);
    assert!(!o.status.success());
    assert!(err(&o).contains("Product"), "{}", err(&o));

    let s = ok(&ec(&e, &["enum", "values", "OrderStatus"]));
    assert!(s.contains("PENDING") && s.contains("CANCELLED"), "{s}");
    let v = json(&ec(&e, &["enum", "search", "ship", "--json"]));
    assert_eq!(v[0]["enum"], "OrderStatus");
    assert_eq!(v[0]["value"], "SHIPPED");
}

#[test]
fn graph_paths_relations_and_checks() {
    let e = Env::new();
    let s = ok(&ec(&e, &["graph", "path", "Query", "Price"]));
    assert!(s.contains("Query.product -> Product.price -> Price"), "{s}");
    assert!(s.contains("query { product { price {"), "{s}");

    let v = json(&gh(&e, &["graph", "path", "User", "Commit", "-k", "3", "--json"]));
    let paths = v["paths"].as_array().unwrap();
    assert_eq!(paths.len(), 3);
    assert!(paths[0]["hops"].as_u64().unwrap_or(0) <= paths[2]["hops"].as_u64().unwrap_or(99), "{v}");

    // required arguments become variables in the skeleton
    let s = ok(&gh(&e, &["graph", "path", "Query", "Issue"]));
    assert!(s.contains("query($"), "{s}");
    let s = ok(&gh(&e, &["graph", "path", "Query", "IssueComment", "--avoid", "Node"]));
    assert!(s.contains("$owner: String!") && s.contains("repository(owner: $owner, name: $name)"), "{s}");

    // avoid a type
    let s = ok(&gh(&e, &["graph", "path", "Query", "Commit", "--avoid", "Node"]));
    assert!(!s.contains("node"), "{s}");

    let s = ok(&gh(&e, &["graph", "relation", "Repository", "Issue"]));
    assert!(s.contains("Issue.repository") && s.contains("Repository.issues"), "{s}");

    let s = ok(&gh(&e, &["graph", "check", "Query.repository.issues.nodes.author<User>.repositories"]));
    assert!(s.contains("valid -> RepositoryConnection!"), "{s}");
    // implicit Query start
    ok(&gh(&e, &["graph", "check", "viewer.login"]));
    let o = gh(&e, &["graph", "check", "Repository.owner.login.x"]);
    assert_eq!(o.status.code(), Some(1));
    assert!(out(&o).contains("SCALAR"), "{}", out(&o));
    let o = gh(&e, &["graph", "check", "Repository.ownr"]);
    assert!(out(&o).contains("owner"), "suggests the right field: {}", out(&o));
    let o = gh(&e, &["graph", "check", "Issue.author<Repository>"]);
    assert_eq!(o.status.code(), Some(1));

    let s = ok(&ec(&e, &["graph", "neighbors", "Order"]));
    assert!(s.contains("Order.customer") && s.contains("Order.lines"), "{s}");
    let s = ok(&ec(&e, &["graph", "neighbors", "Price", "--direction", "in"]));
    assert!(s.contains("Product.price") && s.contains("Order.total"), "{s}");

    let v = json(&ec(&e, &["graph", "export", "--json"]));
    assert!(v["nodes"].as_array().unwrap().len() >= 20);
    assert!(!v["edges"].as_array().unwrap().is_empty());
    let dot = ok(&ec(&e, &["graph", "export", "--format", "dot"]));
    assert!(dot.starts_with("digraph"), "{dot}");
    let mm = ok(&ec(&e, &["graph", "export", "--format", "mermaid"]));
    assert!(mm.starts_with("flowchart"), "{mm}");
}

#[test]
fn operation_validation() {
    let e = Env::new();
    let s = ok(&ec(&e, &["validate", "query Q($id: ID!) { order(id: $id) { status total { amount } } }"]));
    assert!(s.starts_with("valid"), "{s}");
    let o = ec(&e, &["validate", "{ product { nme } }"]);
    assert_eq!(o.status.code(), Some(1));
    assert!(out(&o).contains("nme"), "{}", out(&o));
    let v: Value =
        serde_json::from_str(&out(&ec(&e, &["validate", "{ product { nme } }", "--json"]))).unwrap();
    assert_eq!(v["valid"], false);
    assert!(v["errors"][0]["locations"][0]["line"].is_number(), "{v}");
    // from stdin
    let f = fixture("ecommerce.graphql");
    let o = e.run_stdin(&["--schema-file", &f, "validate", "-"], "{ categories { name } }");
    ok(&o);
}

#[test]
fn output_formats_toon_and_jq() {
    let e = Env::new();
    let t = ok(&ec(&e, &["types", "-o", "toon"]));
    assert!(t.starts_with("[27"), "{t}");
    let s = ok(&ec(&e, &["types", "--json", "--jq", "map(select(.kind == \"UNION\")) | .[0].name"]));
    assert_eq!(s.trim(), "\"SearchResult\"");
    let o = ec(&e, &["types", "--jq", "nope("]);
    assert!(!o.status.success());
}

#[test]
fn viz_writes_self_contained_html() {
    let e = Env::new();
    let p = e.dir.join("v.html");
    let o =
        ec(&e, &["viz", "-O", p.to_str().unwrap(), "--highlight", "Price", "--title", "Shop </script> API"]);
    ok(&o);
    let html = std::fs::read_to_string(&p).unwrap();
    assert!(html.starts_with("<!doctype html>") || html.starts_with("<!DOCTYPE html>"));
    assert!(!html.contains("src=\"http") && !html.contains("href=\"http"), "no external assets");
    assert!(html.contains("\"highlight\":\"Price\""));
    // embedded data cannot close the script tag
    let data_start = html.find("application/json").unwrap();
    let rest = &html[data_start..];
    let end = rest.find("</script>").unwrap();
    assert!(!rest[..end].contains("</"), "unescaped </ inside data");
}

// ---------------------------------------------------------------------------
// against the mock GraphQL server
// ---------------------------------------------------------------------------

#[test]
fn introspection_cache_and_query() {
    let srv = server(&[]);
    let e = Env::new();
    let s = ok(&e.run(&["--url", &srv.url, "schema", "fetch"]));
    assert!(s.contains("27 types"), "{s}");
    let cache = std::fs::read_dir(e.dir.join("cache")).unwrap().count();
    assert!(cache >= 2, "schema and meta files are cached");
    let st = ok(&e.run(&["--url", &srv.url, "cache", "status"]));
    assert!(st.contains("27 types"), "{st}");
    // the introspected schema matches the fixture in minified form
    let a = ok(&e.run(&["--url", &srv.url, "schema", "show", "-m"]));
    let b = ok(&ec(&e, &["schema", "show", "-m"]));
    assert_eq!(a, b);

    let v = json(&e.run(&[
        "--url",
        &srv.url,
        "query",
        "query($sku: String) { product(sku: $sku) { name price { amount currency } category { name } } }",
        "--var",
        "sku=LAMP-1",
        "--json",
    ]));
    assert_eq!(v["data"]["product"]["name"], "Desk lamp");
    assert_eq!(v["data"]["product"]["price"]["amount"], 4900);

    let s = ok(&e.run(&[
        "--url",
        &srv.url,
        "query",
        "--variables",
        "{\"n\": 2}",
        "query($n: Int) { products(first: $n) { totalCount edges { node { sku } } } }",
        "--data-only",
        "--json",
        "--jq",
        ".products.edges | length",
    ]));
    assert_eq!(s.trim(), "2");

    // local validation catches mistakes before sending
    let o = e.run(&["--url", &srv.url, "query", "{ product(sku: \"x\") { nope } }"]);
    assert_eq!(o.status.code(), Some(1));
    assert!(err(&o).contains("nope"), "{}", err(&o));

    // mutations are blocked unless allowed
    let m = "mutation { placeOrder(cartId: \"cart1\") { id status } }";
    let o = e.run(&["--url", &srv.url, "query", m]);
    assert!(!o.status.success());
    assert!(err(&o).contains("--allow-mutations"), "{}", err(&o));
    let v = json(&e.run(&["--url", &srv.url, "query", m, "--allow-mutations", "--json"]));
    assert_eq!(v["data"]["placeOrder"]["status"], "SHIPPED");

    let s = ok(&e.run(&["--url", &srv.url, "cache", "clear"]));
    assert!(s.contains("removed") || s.contains("cleared"), "{s}");
}

#[test]
fn legacy_servers_get_the_fallback_introspection_query() {
    let srv = server(&[("MOCK_LEGACY", "1")]);
    let e = Env::new();
    let s = ok(&e.run(&["--url", &srv.url, "schema", "fetch"]));
    assert!(s.contains("27 types"), "{s}");
}

#[test]
fn disabled_introspection_suggests_a_schema_file() {
    let srv = server(&[("MOCK_NO_INTROSPECTION", "1")]);
    let e = Env::new();
    let o = e.run(&["--url", &srv.url, "schema", "fetch"]);
    assert!(!o.status.success());
    assert!(err(&o).contains("--schema-file") || err(&o).contains("schema ="), "{}", err(&o));
    // queries still work with --no-validate
    let v = json(&e.run(&["--url", &srv.url, "query", "--no-validate", "{ categories { name } }", "--json"]));
    assert_eq!(v["data"]["categories"][0]["name"], "Lighting");
}

#[test]
fn introspection_json_file_is_accepted() {
    let srv = server(&[]);
    let e = Env::new();
    let q = "{ __schema { queryType { name } mutationType { name } subscriptionType { name } types { kind name description fields(includeDeprecated: true) { name description args { name description type { ...T } defaultValue } type { ...T } isDeprecated deprecationReason } inputFields { name description type { ...T } defaultValue } interfaces { ...T } enumValues(includeDeprecated: true) { name description isDeprecated deprecationReason } possibleTypes { ...T } } directives { name description locations args { name description type { ...T } defaultValue } } } } fragment T on __Type { kind name ofType { kind name ofType { kind name ofType { kind name ofType { kind name } } } } }";
    let j = ok(&e.run(&["--url", &srv.url, "query", "--no-validate", q, "--json"]));
    let f = e.dir.join("introspection.json");
    std::fs::write(&f, j).unwrap();
    let s = ok(&e.run(&["--schema-file", f.to_str().unwrap(), "schema", "stats"]));
    assert!(s.contains("27 types"), "{s}");
}

#[test]
fn bearer_header_and_stored_credentials() {
    let srv = server(&[("MOCK_TOKEN", "tok-123"), ("MOCK_REQUIRE_HEADER", "X-Tenant: acme")]);
    let e = Env::new();
    e.write_cfg(&format!(
        "default_endpoint = \"shop\"\n[endpoints.shop]\nurl = \"{}\"\nheaders = {{ \"X-Tenant\" = \"acme\" }}\n",
        srv.url
    ));
    // without the token: 401 and a hint, no login attempt
    let o = e.run(&["schema", "fetch"]);
    assert!(!o.status.success());
    assert!(err(&o).contains("401") && err(&o).contains("creds set-bearer"), "{}", err(&o));

    // secrets on the command line are refused
    let o = e.run(&["creds", "set-bearer", "--value", "tok-123"]);
    assert!(!o.status.success());

    // store it from stdin; the value is never printed
    let o = e.run_stdin(&["creds", "set-bearer", "--stdin"], "tok-123\n");
    let text = ok(&o) + &err(&o);
    assert!(!text.contains("tok-123"), "{text}");
    let l = ok(&e.run(&["creds", "list"]));
    assert!(l.contains("Authorization") && !l.contains("tok-123"), "{l}");
    // overwriting needs --force
    let o = e.run_stdin(&["creds", "set-bearer", "--stdin"], "other\n");
    assert!(!o.status.success() && err(&o).contains("--force"), "{}", err(&o));

    let s = ok(&e.run(&["schema", "fetch"]));
    assert!(s.contains("27 types"), "{s}");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(e.dir.join("credentials.toml")).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    // doctor passes and never shows the value
    let d = e.run(&["doctor"]);
    let t = ok(&d);
    assert!(t.contains("connection") && !t.contains("tok-123"), "{t}");

    // removing the header breaks auth again
    ok(&e.run(&["creds", "unset-header", "Authorization"]));
    let o = e.run(&["schema", "fetch", "--refresh"]);
    assert!(!o.status.success());
}

#[test]
fn env_sourced_header_in_config() {
    let srv = server(&[("MOCK_TOKEN", "from-env")]);
    let e = Env::new();
    e.write_cfg(&format!(
        "[endpoints.shop]\nurl = \"{}\"\nheaders = {{ Authorization = {{ env = \"SHOP_TOKEN\", format = \"Bearer {{}}\" }} }}\n",
        srv.url
    ));
    let o = e.cmd(&["-e", "shop", "schema", "fetch"]).env("SHOP_TOKEN", "from-env").output().unwrap();
    ok(&o);
    let o = e.cmd(&["-e", "shop", "schema", "fetch", "--refresh"]).env_remove("SHOP_TOKEN").output().unwrap();
    assert!(!o.status.success());
    assert!(err(&o).contains("SHOP_TOKEN"), "{}", err(&o));
}

#[test]
fn metadata_sources() {
    let srv = server(&[("MOCK_TOKEN", "t")]);
    let base = srv.url.trim_end_matches("/graphql");
    let e = Env::new();
    e.write_cfg(&format!(
        r#"
[endpoints.shop]
url = "{url}"
headers = {{ Authorization = "Bearer t" }}

[endpoints.shop.metadata.catalog]
url = "{base}/meta/search?q={{query}}&limit={{limit}}"
use_endpoint_auth = true
jq = ".results"
description = "Catalog search"

[endpoints.shop.metadata.post]
url = "{base}/meta/search"
method = "POST"
body = '{{"q": "{{query}}", "limit": {{limit}}}}'
use_endpoint_auth = true
jq = ".results | map(.name)"
"#,
        url = srv.url
    ));
    let l = ok(&e.run(&["-e", "shop", "meta", "list"]));
    assert!(l.contains("catalog") && l.contains("Catalog search"), "{l}");
    let v = json(&e.run(&["-e", "shop", "meta", "search", "lamp", "-s", "catalog", "--json"]));
    assert_eq!(v["results"][0]["id"], "p1");
    let v = json(&e.run(&["-e", "shop", "meta", "search", "a", "--json", "--limit", "2"]));
    let arr = v.as_array().unwrap();
    assert_eq!(arr.len(), 2, "both sources: {v}");
    let post = arr.iter().find(|s| s["source"] == "post").unwrap();
    assert_eq!(post["results"].as_array().unwrap().len(), 2);
    let o = e.run(&["-e", "shop", "meta", "search", "x", "-s", "nope"]);
    assert!(!o.status.success());
}

#[test]
fn endpoints_and_profiles() {
    let srv = server(&[("MOCK_TOKEN", "work-token")]);
    let e = Env::new();
    e.write_cfg(&format!(
        r#"
default_endpoint = "shop"
[endpoints.shop]
url = "{url}"
profile = "home"

[endpoints.shop.profiles.work]
headers = {{ Authorization = "Bearer work-token" }}

[endpoints.local]
schema = "{file}"
"#,
        url = srv.url,
        file = fixture("ecommerce.graphql").replace('\\', "/")
    ));
    let s = ok(&e.run(&["endpoints"]));
    assert!(s.contains("shop") && s.contains("local"), "{s}");
    let o = e.run(&["schema", "fetch"]);
    assert!(!o.status.success(), "home profile has no token");
    ok(&e.run(&["--profile", "work", "schema", "fetch"]));
    ok(&e.run(&["--account", "work", "types"]));
    let s = ok(&e.run(&["-e", "local", "schema", "stats"]));
    assert!(s.contains("27 types"), "{s}");
}

#[test]
fn query_errors_set_exit_code() {
    let srv = server(&[]);
    let e = Env::new();
    let o = e.run(&["--url", &srv.url, "query", "--no-validate", "{ nope }", "--json"]);
    assert_eq!(o.status.code(), Some(1));
    let v: Value = serde_json::from_str(&out(&o)).unwrap();
    assert!(v["errors"].is_array(), "{v}");
}
