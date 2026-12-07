#!/usr/bin/env bash
# Smoke test against a real public GraphQL endpoint (no auth). Writes a transcript to stdout.
# Usage: scripts/smoke-public.sh [path/to/gqlcli] [endpoint-url]
set -u
B=${1:-target/debug/gqlcli}
U=${2:-https://countries.trevorblades.com/}
T=$(mktemp -d)
export HOME="$T" XDG_CONFIG_HOME="$T/xdg" GQLCLI_CACHE_DIR="$T/cache"
unset GQLCLI_CONFIG GQLCLI_CREDENTIALS GQLCLI_ENDPOINT GQLCLI_PROFILE
run() {
  printf '$ gqlcli'; printf ' %q' "$@"; printf '\n'
  "$B" "$@" 2>&1
  echo "(exit $?)"; echo
}
echo "# gqlcli smoke test against $U"
echo "# $(date -u +%Y-%m-%dT%H:%MZ), $("$B" --version)"
echo
run --url "$U" schema fetch
run --url "$U" schema stats
run --url "$U" schema show --minify
run --url "$U" search language --limit 3
run --url "$U" graph path Query Language
run --url "$U" graph check 'country.continent.countries.languages.name'
run --url "$U" validate '{ country(code: "CH") { name capitol } }'
run --url "$U" query 'query($c: ID!) { country(code: $c) { name capital currency languages { name } continent { name } } }' --var c=CH --data-only --json
run --url "$U" query '{ countries(filter: { continent: { eq: "EU" } }) { code } }' --json --jq '.data.countries | length'
run --url "$U" types -o toon --kind object
run --url "$U" doctor
run --url "$U" viz -O "$T/countries.html"
rm -rf "$T"
