#!/usr/bin/env bash
# scripts/check-walk-arms.sh passes on the walker and fails on a copy of it with
# one untagged site of each kind it looks for, and passes that copy once the
# site is tagged.
set -u
cd "$(dirname "$0")/../.." || exit
scratch=$(mktemp -d)
trap 'rm -rf "$scratch"' EXIT
rc=0

scripts/check-walk-arms.sh >/dev/null 2>&1 || { echo "fails on the walker"; rc=1; }

sites=(
  'let a = x.unwrap_or_else(|| 1);'
  'let a = x.or_else(|| Some(1));'
  'let a = x.map_or(0, |v| v);'
  'let a = x.map_or_else(|| 0, |v| v);'
  'let a: Vec<i32> = v.iter().filter_map(|e| *e).collect();'
  'match x {@@None => 0,@@Some(v) => v,@@};'
  'let a = usize::try_from(1_i64).ok()?;'
  'let a = x?;'
  'let a = x.unwrap_or(1);'
)
for site in "${sites[@]}"; do
  for tagged in no yes; do
    rm -rf "$scratch/walk"; cp -r src/lineage/walk "$scratch/walk"
    # A site of several lines (`@@` between them) has the site on its second.
    mapfile -t parts < <(sed 's/@@/\n/g' <<<"$site")
    body=""
    for i in "${!parts[@]}"; do
      if (( i == (${#parts[@]} > 1 ? 1 : 0) )) && [[ $tagged == yes ]]; then
        body+="    // walk: n/a(planted)"$'\n'
      fi
      body+="    ${parts[$i]}"$'\n'
    done
    printf '\nfn planted(x: Option<i32>, v: &[Option<i32>]) -> Option<i32> {\n%s    None\n}\n' \
      "$body" >>"$scratch/walk/mod.rs"
    if scripts/check-walk-arms.sh "$scratch/walk" >/dev/null 2>&1; then
      [[ $tagged == no ]] && { echo "passes with an untagged: $site"; rc=1; }
    else
      [[ $tagged == yes ]] && { echo "fails with a tagged: $site"; rc=1; }
    fi
  done
done

[[ $rc == 0 ]] && echo "check-walk-arms flags each kind of untagged site and passes the walker"
exit $rc
