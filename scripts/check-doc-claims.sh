#!/usr/bin/env bash
# The documentation states no guarantee the code no longer gives: backing views are
# owner-only (no grant on the table reaches them), value-lock tags are keyed with a
# server secret, and some pg_tviews locks do block readers. No release carries a GPG
# signature: they are signed by Sigstore only (docs/security/verify-release.md). The security docs state
# the control file's superuser flag, and name no placeholder contact (E1-11). The
# source paths they name exist.
set -euo pipefail
cd "$(dirname "$0")/.."

stale=(
  "follow the table's grants"
  "privileges follow the table"
  "backing view privileges follow"
  "computable without a server"
  "Readers are never blocked"
  "your-org/"
  "your-domain"
  "GPG maintainer signature"
  "GPG signature verification"
  "GPG signing"
  "Maintainer GPG Keys"
  "tar.gz.asc"
)

bad=""
for phrase in "${stale[@]}"; do
  if hits=$(grep -rniF -- "$phrase" docs README.md SECURITY.md); then
    bad+="$hits"$'\n'
  fi
done

flag=$(sed -nE 's/^superuser[[:space:]]*=[[:space:]]*(true|false).*/\1/p' pg_tviews.control)
if ! grep -qF "\`pg_tviews.control\` sets \`superuser = $flag\`" docs/security/architecture.md; then
  bad+="docs/security/architecture.md: does not say \`pg_tviews.control\` sets \`superuser = $flag\`"$'\n'
fi

# Every source path a page names exists: a file (`src/refresh/mod.rs`, with or
# without `:line`) or a module directory (`src/delta/`). ADRs record decisions
# as taken and keep the paths of their time; the release notes and changelog too.
while IFS= read -r hit; do
  file=${hit%%:*} rest=${hit#*:}; line=${rest%%:*} path=${rest#*:}
  [[ -e $path ]] || bad+="$file:$line: names $path, which does not exist"$'\n'
done < <(grep -rnoE '\bsrc/[A-Za-z0-9_/]+(\.rs|/)' architecture.md docs --include='*.md' \
           | grep -vE '^docs/(adr/|release-notes|CHANGELOG)' || true)

# The source tree drawn in docs/development.md: each entry under `src/` exists.
while IFS=: read -r line name; do
  [[ -e src/$name ]] || bad+="docs/development.md:$line: the src/ tree shows $name, which does not exist"$'\n'
done < <(awk '/^src\/$/ { t = 1; next } t && !/^[├└│]/ { t = 0 }
  t { sub(/[ \t]+#.*/, ""); sub(/^[├└│─ ]+/, ""); n = split($0, a, /, */)
      for (i = 1; i <= n; i++) if (a[i] != "") print NR ":" a[i] }' docs/development.md)

if [[ -n "$bad" ]]; then
  echo "Stale documentation claims:"
  printf '%s' "$bad"
  exit 1
fi
