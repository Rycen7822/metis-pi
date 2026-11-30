#!/usr/bin/env bash
set -euo pipefail
here=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
src="$here/../../references/semble"
data=${UNIFIED_BENCH_DATA:-"$here/data"}
python=${BENCH_PYTHON:-/usr/bin/python3.12}
node --input-type=module -e 'await import(process.argv[1]).then(({checkSources}) => checkSources())' "$here/workspace.mjs"
vendor="$data/vendor"
mkdir -p -- "$vendor"
[[ ! -e "$vendor/py" ]] || { echo "$vendor/py already present; not overwriting" >&2; exit 1; }
stage=$(mktemp -d "$vendor/.semble.XXXXXXXX")
trap 'rm -rf -- "$stage"' EXIT
export UV_CACHE_DIR="$vendor/uv-cache"
uv export --project "$src" --format requirements.txt --frozen --no-emit-project --no-dev --no-header \
  --output-file "$stage/requirements.txt" >/dev/null
uv pip install --require-hashes --link-mode copy --python "$python" --target "$stage/py" -r "$stage/requirements.txt"
mv -T -- "$stage/py" "$vendor/py"
