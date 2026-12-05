#!/usr/bin/env bash
# The modules of the crate form layers: each names (`crate::<module>`) only
# modules below it, so no two of them depend on each other, directly or through a
# third. LAYERS below lists every module of src/lib.rs, bottom first; a module
# missing from it, or listed and gone, fails the check. Comments and tests do not
# count. `decide`, the bottom layer, names no other module of the crate and no
# `pgrx` or `pg_sys` at all: it builds alone (decide/Cargo.toml).
#
# A ratchet: the edges up the order that existed when the list was written are
# ALLOWED below, one `module:named` each. A new upward edge fails; so does an
# allowance whose edge is gone, which is then deleted from the list. Breaking the
# remaining ones: https://github.com/fraiseql/pg_tviews/issues/342.
#
# Prints the violations; exits 1 on any. SRC overrides the source directory (the
# self-test, test/scripts/check-module-layers-test.sh).
set -u
cd "$(dirname "$0")/.."
SRC=${SRC:-src}
LAYERS=(decide suspend internal_ddl config mutant error cache metrics utils validation 
  revision jsonb_delta owner audit visibility lineage catalog stats publish queue 
  concurrency time_drain boundary refresh propagate flush guard dependency install_sql 
  invalid lifecycle replica_role ddl admin replication report rebuild_worker executor 
  delta trigger hooks health api)
ALLOWED=(catalog:guard executor:trigger flush:executor flush:invalid flush:lifecycle
  publish:queue refresh:invalid refresh:lifecycle refresh:replica_role suspend:admin
  time_drain:flush)
python3 - "$SRC" "${LAYERS[*]}" "${ALLOWED[*]}" <<'PY'
import os, re, sys
src, layers, allowed = sys.argv[1], sys.argv[2].split(), set(sys.argv[3].split())
rank = {m: i for i, m in enumerate(layers)}
declared = re.findall(r'^\s*(?:pub(?:\(crate\))?\s+)?mod\s+([a-z_]+)\s*;',
                      open(f'{src}/lib.rs').read(), re.M)
bad = [f'{src}/lib.rs: module {m} is not in LAYERS' for m in declared if m not in rank]
bad += [f'LAYERS lists {m}, which src/lib.rs does not declare' for m in layers if m not in declared]
def files(m):
    if os.path.isdir(f'{src}/{m}'):
        for r, _, fs in os.walk(f'{src}/{m}'):
            if '/tests' in r:
                continue
            for f in fs:
                if f.endswith('.rs') and f != 'tests.rs':
                    yield os.path.join(r, f)
    if os.path.exists(f'{src}/{m}.rs'):
        yield f'{src}/{m}.rs'
seen = set()
for m in layers:
    for f in files(m):
        in_tests = False
        for n, line in enumerate(open(f), 1):
            s = line.strip()
            if s.startswith('#[cfg(test)]'):
                in_tests = True
            if in_tests or s.startswith('//'):
                continue
            for t in sorted(set(re.findall(r'crate::([a-z_]+)', line))):
                if t in rank and rank[t] > rank[m]:
                    seen.add(f'{m}:{t}')
                    if f'{m}:{t}' not in allowed:
                        bad.append(f'{f}:{n}: {m} names {t}, above it')
bad += [f'ALLOWED lists {e}, an edge that is gone: delete it' for e in sorted(allowed - seen)]
# The decisions are plain Rust: no pgrx, no pg_sys, no crate module.
for f in files('decide'):
    for n, line in enumerate(open(f), 1):
        s = line.strip()
        if s.startswith('//'):
            continue
        if re.search(r'\b(pgrx|pg_sys)\b|crate::', s):
            bad.append(f'{f}:{n}: decide names pgrx, pg_sys or another module: {s}')
if bad:
    print('modules out of their layers (order, bottom first: ' + ' < '.join(layers) + '):')
    print('\n'.join(bad))
    sys.exit(1)
print(f'the modules form layers ({len(layers)} modules, {len(allowed)} allowed upward edges)')
PY
