#!/usr/bin/env bash
# test_features.sh: print the --features list the Test, Slow Tests, Coverage
# and CodSpeed jobs build: every feature of every workspace package except
# `default` and the dhat ones. dhat-heap makes dhat::Alloc the global
# allocator of every test and bench binary and of the CLI they spawn, and
# dhat takes one global lock on every allocation even when no profiler runs
# (#950). The list is read from the manifests, so a new feature is tested
# without editing it.
#
#   features=$(scripts/ci/test_features.sh)
#   cargo nextest run --locked --features "$features" --profile quick
#
# Package names as arguments keep only those packages' features, for a build
# of part of the workspace: cargo rejects features of packages it leaves out.
#
# The dhat-only memory guards run in the Check job, with --all-features.
set -euo pipefail
cd "$(dirname "$0")/../.."

features=$(cargo metadata --locked --no-deps --format-version 1 | jq -r '
  [.packages[] | .name as $p | .features | keys[]
   | select(. != "default" and (startswith("dhat") | not))
   | "\($p)/\(.)"] | join(",")')

if [ -z "$features" ]; then
  echo "test_features.sh: found no workspace features" >&2
  exit 1
fi

# A feature that turns dhat on indirectly (say `profiling = ["dhat-heap"]`)
# passes the name filter above; the resolved dependency graph does not.
graph=$(cargo tree --locked --features "$features" -e normal,build,dev \
  --prefix none --format '{p}')
if grep -q '^dhat v' <<<"$graph"; then
  echo "test_features.sh: these features still build dhat: $features" >&2
  exit 1
fi

if ! grep -qF "\"$features\"" .cargo/config.toml; then
  echo "test_features.sh: set the --features of the nt alias in .cargo/config.toml to: $features" >&2
  exit 1
fi

# `grep .` fails on an empty list, such as a misspelled package's.
jq -rn --arg features "$features" '[$features | split(",")[]
  | select($ARGS.positional == [] or (split("/")[0] | IN($ARGS.positional[])))]
  | join(",")' --args "$@" | grep .
