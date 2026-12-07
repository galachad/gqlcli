//! Mock GraphQL server used by the end-to-end tests and for local experiments.
//!
//! `mock_server [SCHEMA.graphql]` serves the schema (default: the e-commerce fixture) on
//! `127.0.0.1:<random port>` and prints `http://127.0.0.1:PORT/graphql` as the first stdout line.
//! Queries are executed with apollo-compiler's resolver API over a small in-memory data set,
//! including full introspection.
//!
//! Routes:
//! - `POST /graphql`  GraphQL over HTTP (`{"query", "variables", "operationName"}`)
//! - `GET /meta/search?q=..&limit=..` and `POST /meta/search` (`{"q": ..}`): a fake
//!   "metadata" search service returning `{"results": [{"id", "name", "kind"}]}`
//!
//! Environment:
//! - `MOCK_TOKEN=<t>`: require `Authorization: Bearer <t>` (401 + WWW-Authenticate otherwise)
//! - `MOCK_REQUIRE_HEADER=Name:Value`: require that header too (401 otherwise)
//! - `MOCK_LEGACY=1`: reject introspection that asks for newer fields (`specifiedByURL`,
//!   `isRepeatable`, `includeDeprecated` on args), like older servers do
//! - `MOCK_NO_INTROSPECTION=1`: refuse introspection
//! - `MOCK_LOG=<file>`: append one line per request (`<path> <first 60 chars of query>`)

use apollo_compiler::resolvers::{Execution, FieldError, ObjectValue, ResolveInfo, ResolvedValue};
use apollo_compiler::schema::ExtendedType;
use apollo_compiler::validation::Valid;
use apollo_compiler::{ExecutableDocument, Schema};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};

const DEFAULT_SCHEMA: &str = include_str!("../tests/fixtures/ecommerce.graphql");

type Db = HashMap<String, Value>;

fn db() -> Db {
    let entities = json!([
        {"__typename": "Customer", "id": "c1", "createdAt": "2026-01-02T10:00:00Z", "email": "ada@example.com", "name": "Ada",
         "cart": "cart1", "addresses": [{"street": "Main 1", "city": "Basel", "country": "CH", "zip": "4051"}],
         "orders": {"edges": [{"cursor": "o1", "node": "o1"}], "pageInfo": {"hasNextPage": false, "endCursor": "o1"}}},
        {"__typename": "Product", "id": "p1", "sku": "LAMP-1", "name": "Desk lamp", "description": "Warm light",
         "price": {"amount": 4900, "currency": "CHF"}, "category": "cat1", "reviews": ["r1"], "stock": 3,
         "inventory": {"available": 3, "warehouse": "BSL"}},
        {"__typename": "Product", "id": "p2", "sku": "CABLE-2", "name": "Cable", "description": null,
         "price": {"amount": 900, "currency": "CHF"}, "category": "cat1", "reviews": [], "stock": 40,
         "inventory": {"available": 40, "warehouse": null}},
        {"__typename": "Product", "id": "p3", "sku": "SOCKET-3", "name": "Wall socket", "description": "Type 13",
         "price": {"amount": 1500, "currency": "EUR"}, "category": "cat2", "reviews": [], "stock": 0,
         "inventory": null},
        {"__typename": "Category", "id": "cat1", "name": "Lighting", "parent": null},
        {"__typename": "Category", "id": "cat2", "name": "Installation", "parent": "cat1"},
        {"__typename": "Review", "id": "r1", "createdAt": "2026-02-01T08:00:00Z", "rating": 5, "body": "Great", "author": "c1", "product": "p1"},
        {"__typename": "Cart", "id": "cart1", "items": [{"product": "p2", "quantity": 2}], "total": {"amount": 1800, "currency": "CHF"}},
        {"__typename": "Order", "id": "o1", "createdAt": "2026-03-01T12:00:00Z", "status": "SHIPPED", "customer": "c1",
         "lines": [{"product": "p1", "quantity": 1, "unitPrice": {"amount": 4900, "currency": "CHF"}}],
         "total": {"amount": 4900, "currency": "CHF"}}
    ]);
    entities.as_array().unwrap().iter().map(|e| (e["id"].as_str().unwrap().to_string(), e.clone())).collect()
}

struct Obj {
    ty: String,
    v: Value,
    db: &'static Db,
}

fn connection(db: &Db, ty: &str, first: usize) -> Value {
    let mut ids: Vec<&String> = db.iter().filter(|(_, e)| e["__typename"] == ty).map(|(k, _)| k).collect();
    ids.sort();
    let total = ids.len();
    let edges: Vec<Value> = ids.iter().take(first).map(|id| json!({"cursor": id, "node": id})).collect();
    json!({"edges": edges, "pageInfo": {"hasNextPage": total > first, "endCursor": ids.get(first.min(total).saturating_sub(1))}, "totalCount": total})
}

impl Obj {
    fn root(&self, field: &str, args: &Value) -> Option<Value> {
        let s = |k: &str| args[k].as_str().map(str::to_string);
        Some(match (self.ty.as_str(), field) {
            ("Query", "node" | "customer" | "order") => s("id").map(Value::String).unwrap_or(Value::Null),
            ("Query", "product") => match (s("id"), s("sku")) {
                (Some(id), _) => json!(id),
                (None, Some(sku)) => self
                    .db
                    .values()
                    .find(|e| e["sku"] == sku.as_str())
                    .map(|e| e["id"].clone())
                    .unwrap_or(Value::Null),
                _ => Value::Null,
            },
            ("Query", "products") => {
                connection(self.db, "Product", args["first"].as_u64().unwrap_or(10) as usize)
            }
            ("Query", "categories") => json!(["cat1", "cat2"]),
            ("Query", "search") => {
                let t = s("text").unwrap_or_default().to_lowercase();
                let mut hits: Vec<&Value> = self
                    .db
                    .values()
                    .filter(|e| matches!(e["__typename"].as_str(), Some("Product" | "Customer" | "Category")))
                    .filter(|e| e["name"].as_str().is_some_and(|n| n.to_lowercase().contains(&t)))
                    .collect();
                hits.sort_by_key(|e| e["id"].as_str().unwrap_or("").to_string());
                json!(
                    hits.iter()
                        .take(args["limit"].as_u64().unwrap_or(5) as usize)
                        .map(|e| e["id"].clone())
                        .collect::<Vec<_>>()
                )
            }
            ("Mutation", "addToCart") => json!("cart1"),
            ("Mutation", "placeOrder") => json!("o1"),
            ("Mutation", "cancelOrder") => {
                let mut o = self.db["o1"].clone();
                o["status"] = json!("REFUNDED");
                o
            }
            _ => return None,
        })
    }

    /// Turn a stored value into a resolved value for a field of declared named type `ty`.
    fn resolve<'a>(&self, ty: &str, v: Value, schema: &Schema) -> ResolvedValue<'a> {
        match v {
            Value::Null => ResolvedValue::null(),
            Value::Array(items) => {
                let schema_ty = ty.to_string();
                let rs: Vec<ResolvedValue<'a>> =
                    items.into_iter().map(|i| self.resolve(&schema_ty, i, schema)).collect();
                ResolvedValue::list(rs)
            }
            other => match schema.types.get(ty) {
                Some(ExtendedType::Object(_) | ExtendedType::Interface(_) | ExtendedType::Union(_)) => {
                    let obj = match other {
                        Value::String(id) => match self.db.get(&id) {
                            Some(e) => e.clone(),
                            None => return ResolvedValue::null(),
                        },
                        o => o,
                    };
                    let concrete = obj["__typename"].as_str().unwrap_or(ty).to_string();
                    ResolvedValue::object(Obj { ty: concrete, v: obj, db: self.db })
                }
                _ => ResolvedValue::leaf(serde_json_bytes::Value::from(other)),
            },
        }
    }
}

impl ObjectValue for Obj {
    fn type_name(&self) -> &str {
        &self.ty
    }

    fn resolve_field<'a>(&'a self, info: &'a ResolveInfo<'a>) -> Result<ResolvedValue<'a>, FieldError> {
        let name = info.field_name();
        let args = serde_json::to_value(info.arguments()).unwrap_or_default();
        let ty = info.field_definition().ty.inner_named_type().to_string();
        let v = match self.root(name, &args) {
            Some(v) => v,
            None => match self.v.get(name) {
                Some(v) => v.clone(),
                None if matches!(self.ty.as_str(), "Query" | "Mutation") => {
                    return Err(FieldError {
                        message: format!("mock has no resolver for {}.{name}", self.ty),
                    });
                }
                None => Value::Null,
            },
        };
        Ok(self.resolve(&ty, v, info.schema()))
    }
}

struct Req {
    method: String,
    path: String,
    headers: HashMap<String, String>,
    body: String,
}

fn read_req(stream: &TcpStream) -> Option<Req> {
    let mut reader = BufReader::new(stream.try_clone().ok()?);
    let mut line = String::new();
    if reader.read_line(&mut line).ok()? == 0 {
        return None;
    }
    let mut parts = line.split_whitespace();
    let method = parts.next()?.to_string();
    let path = parts.next()?.to_string();
    let mut headers = HashMap::new();
    loop {
        let mut l = String::new();
        reader.read_line(&mut l).ok()?;
        let l = l.trim_end().to_string();
        if l.is_empty() {
            break;
        }
        if let Some((k, v)) = l.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }
    let len: usize = headers.get("content-length").and_then(|v| v.parse().ok()).unwrap_or(0);
    let mut body = vec![0u8; len];
    reader.read_exact(&mut body).ok()?;
    Some(Req { method, path, headers, body: String::from_utf8_lossy(&body).into_owned() })
}

fn respond(mut s: TcpStream, status: u16, extra: &[(String, String)], body: &str) {
    let mut out = format!("HTTP/1.1 {status} X\r\nContent-Type: application/json\r\n");
    for (k, v) in extra {
        out.push_str(&format!("{k}: {v}\r\n"));
    }
    out.push_str(&format!("Content-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()));
    let _ = s.write_all(out.as_bytes());
}

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

fn authorized(req: &Req) -> bool {
    if let Some(t) = env("MOCK_TOKEN") {
        if req.headers.get("authorization").map(String::as_str) != Some(&format!("Bearer {t}")) {
            return false;
        }
    }
    if let Some(h) = env("MOCK_REQUIRE_HEADER") {
        let (k, v) = h.split_once(':').unwrap_or((&h, ""));
        if req.headers.get(&k.trim().to_ascii_lowercase()).map(|s| s.trim()) != Some(v.trim()) {
            return false;
        }
    }
    true
}

fn graphql(schema: &Valid<Schema>, db: &'static Db, body: &str) -> Value {
    let msg: Value = match serde_json::from_str(body) {
        Ok(v) => v,
        Err(e) => return json!({"errors": [{"message": format!("invalid JSON body: {e}")}]}),
    };
    let query = msg["query"].as_str().unwrap_or("");
    let introspection = query.contains("__schema") || query.contains("__type(");
    if introspection && env("MOCK_NO_INTROSPECTION").is_some() {
        return json!({"errors": [{"message": "GraphQL introspection is not allowed"}]});
    }
    if introspection && env("MOCK_LEGACY").is_some() {
        for f in ["specifiedByURL", "isRepeatable"] {
            if query.contains(f) {
                return json!({"errors": [{"message": format!("Cannot query field \"{f}\" on type \"__Type\".")}]});
            }
        }
    }
    let doc = match ExecutableDocument::parse_and_validate(schema, query, "request.graphql") {
        Ok(d) => d,
        Err(e) => {
            let errs: Vec<Value> =
                e.errors.iter().map(|d| serde_json::to_value(d.to_json()).unwrap_or_default()).collect();
            return json!({"errors": errs});
        }
    };
    let vars: apollo_compiler::response::JsonMap = match &msg["variables"] {
        Value::Object(m) => {
            serde_json_bytes::Value::from(Value::Object(m.clone())).as_object().cloned().unwrap_or_default()
        }
        _ => Default::default(),
    };
    let exec = match Execution::new(schema, &doc).operation_name(msg["operationName"].as_str()) {
        Ok(x) => x,
        Err(e) => return json!({"errors": [{"message": e.message().to_string()}]}),
    };
    let op_ty = doc
        .operations
        .get(msg["operationName"].as_str())
        .map(|o| o.object_type().to_string())
        .unwrap_or_else(|_| "Query".into());
    let root = Obj { ty: op_ty, v: json!({}), db };
    match exec.raw_variable_values(&vars).enable_schema_introspection(true).execute_sync(&root) {
        Ok(r) => serde_json::to_value(r).unwrap_or_default(),
        Err(e) => json!({"errors": [{"message": e.message().to_string()}]}),
    }
}

fn meta(db: &Db, q: &str, limit: usize) -> Value {
    let ql = q.to_lowercase();
    let mut hits: Vec<Value> = db
        .values()
        .filter(|e| e["name"].as_str().is_some_and(|n| n.to_lowercase().contains(&ql)))
        .map(|e| json!({"id": e["id"], "name": e["name"], "kind": e["__typename"]}))
        .collect();
    hits.sort_by_key(|h| h["id"].as_str().unwrap_or("").to_string());
    hits.truncate(limit);
    json!({"results": hits, "query": q})
}

fn main() {
    let sdl = match std::env::args().nth(1) {
        Some(p) => std::fs::read_to_string(&p).unwrap_or_else(|e| panic!("cannot read {p}: {e}")),
        None => DEFAULT_SCHEMA.to_string(),
    };
    let schema: &'static Valid<Schema> =
        Box::leak(Box::new(Schema::parse_and_validate(sdl, "schema.graphql").expect("valid schema")));
    let db: &'static Db = Box::leak(Box::new(db()));
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    println!("{base}/graphql");
    std::io::stdout().flush().unwrap();
    for stream in listener.incoming() {
        let Ok(stream) = stream else { break };
        let base = base.clone();
        std::thread::spawn(move || {
            let Some(req) = read_req(&stream) else { return };
            if let Some(log) = env("MOCK_LOG") {
                let q: Value = serde_json::from_str(&req.body).unwrap_or_default();
                let line = q["query"].as_str().unwrap_or("").replace('\n', " ");
                let line: String = line.chars().take(60).collect();
                if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(log) {
                    let _ = writeln!(f, "{} {} {line}", req.method, req.path);
                }
            }
            if !authorized(&req) {
                let hdr = vec![("WWW-Authenticate".to_string(), "Bearer realm=\"mock\"".to_string())];
                return respond(stream, 401, &hdr, r#"{"errors":[{"message":"unauthorized"}]}"#);
            }
            let url = url::Url::parse(&format!("{base}{}", req.path)).unwrap();
            match (req.method.as_str(), url.path()) {
                ("POST", "/graphql") => {
                    respond(stream, 200, &[], &graphql(schema, db, &req.body).to_string())
                }
                ("GET", "/meta/search") => {
                    let p: HashMap<String, String> = url.query_pairs().into_owned().collect();
                    let limit = p.get("limit").and_then(|l| l.parse().ok()).unwrap_or(10);
                    respond(
                        stream,
                        200,
                        &[],
                        &meta(db, p.get("q").map(String::as_str).unwrap_or(""), limit).to_string(),
                    )
                }
                ("POST", "/meta/search") => {
                    let b: Value = serde_json::from_str(&req.body).unwrap_or_default();
                    let limit = b["limit"].as_u64().unwrap_or(10) as usize;
                    respond(stream, 200, &[], &meta(db, b["q"].as_str().unwrap_or(""), limit).to_string())
                }
                _ => respond(stream, 404, &[], r#"{"error":"not found"}"#),
            }
        });
    }
}
