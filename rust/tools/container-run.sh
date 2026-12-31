#!/usr/bin/env bash
# Container entrypoint and drop-in for the overture-tiles image's run.sh: takes the same environment variables,
# builds the theme's PMTiles with overture-tiles instead of Planetiler, and uploads them to OUTPUT.
#
#   THEME            theme to tile: addresses, base, buildings, divisions, places or transportation (required)
#   OUTPUT           S3 prefix to upload <theme>.pmtiles to (required)
#   SOURCE_OVERRIDE  S3 prefix holding the theme's type=*/*.parquet, read with the task's credentials
#   RELEASE          Overture release to read when there is no SOURCE_OVERRIDE, e.g. 2026-10-21.0 or latest
#   BBOX             minLon,minLat,maxLon,maxLat: only build tiles that touch this box. Like Planetiler's --bounds;
#                    run.sh's BBOX only filters the input, so its tiles reach beyond the box.
#   SKIP_UPLOAD      true to keep the archive in the container
#   S3_REGION        region of SOURCE_OVERRIDE and OUTPUT (default: us-west-2)
#   TILES_VERSION    value for the metadata description (default: dev)
#   EXTRA_ARGS       more `overture-tiles build` options, e.g. "--format mlt"
#   CUSTOM_PROFILE and CUSTOM_SCRIPT are not supported, as in run.sh.
set -euo pipefail

output=${OUTPUT:?Error: OUTPUT environment variable is required}
theme=${THEME:?Error: THEME environment variable is required}
release=${RELEASE:-}
source_override=${SOURCE_OVERRIDE:-}
skip_upload=${SKIP_UPLOAD:-false}
s3_region=${S3_REGION:-us-west-2}
if [ -n "${CUSTOM_PROFILE:-}" ] || [ -n "${CUSTOM_SCRIPT:-}" ]; then
  echo "Error: Custom profile/script support not yet implemented" >&2
  exit 1
fi
if [ -z "$source_override" ] && [ -z "$release" ]; then
  echo "Error: Either RELEASE or SOURCE_OVERRIDE environment variable must be provided" >&2
  exit 1
fi
data=${DATA_DIR:-/data}
mkdir -p "$data"

echo "$(overture-tiles --version); cpus: $(nproc); disk: $(df -h --output=avail "$data" | tail -1 | tr -d ' ') free"
args=(--theme "$theme" --output "$data/$theme.pmtiles" --tiles-version "${TILES_VERSION:-dev}")
[ -z "${BBOX:-}" ] || args+=("--bbox=$BBOX")
# Fargate shows more memory in /proc/meminfo than the task has and sets no cgroup limit, so plan for the task's
# memory from the ECS task metadata, or this container's own limit when it is smaller.
if [ -n "${ECS_CONTAINER_METADATA_URI_V4:-}" ]; then
  limit_mib() {
    curl -sf "$1" | python3 -c 'import json, sys; print(json.load(sys.stdin)["Limits"]["Memory"])' 2> /dev/null || true
  }
  task_mib=$(limit_mib "$ECS_CONTAINER_METADATA_URI_V4/task")
  container_mib=$(limit_mib "$ECS_CONTAINER_METADATA_URI_V4")
  memory_mib=$(printf '%s\n' "$task_mib" "$container_mib" | awk '$1 > 0' | sort -n | head -1)
  if [ -n "$memory_mib" ]; then
    echo "task memory: ${task_mib:-unknown} MiB, container memory: ${container_mib:-unknown} MiB"
    args+=(--memory "$(awk -v m="$memory_mib" 'BEGIN { printf "%.1f", m * 1048576 / 1e9 }')")
  fi
fi

now() { date +%s.%N; }
t0=$(now)
if [ -n "$source_override" ]; then
  echo "Downloading from override source: $source_override"
  AWS_REGION="$s3_region" s5cmd sync "${source_override%/}/*" "$data/theme=$theme/" > /dev/null
  args+=(--data "$data")
elif [ -n "${BBOX:-}" ]; then
  # only the row groups that touch the box are read, over HTTPS
  args+=(--release "$release" --cache "$data/cache")
else
  echo "Downloading from Overture release: $release"
  [ "$release" != latest ] || release=$(overture-tiles releases | sed -n 's/ (latest)$//p')
  AWS_REGION=us-west-2 s5cmd --no-sign-request sync \
    "s3://overturemaps-us-west-2/release/$release/theme=$theme/*" "$data/theme=$theme/" > /dev/null
  args+=(--data "$data")
fi
t1=$(now)
# shellcheck disable=SC2086 # EXTRA_ARGS holds several options
/usr/bin/time -v overture-tiles build "${args[@]}" ${EXTRA_ARGS:-}
t2=$(now)
# remove the input, as storage may be shared with other containers on the host
rm -rf "${data:?}/theme=$theme" "$data/cache"
if [ "$skip_upload" != true ]; then
  # 64 parts of 64 MB at once: s5cmd's default, 5 parts of 50 MB, uploads at 0.4 GB/s and this at 2.3 to 3.3 GB/s
  AWS_REGION="$s3_region" s5cmd cp -c 64 -p 64 "$data/$theme.pmtiles" "${output%/}/" > /dev/null
  # the copy on S3 is the result. Left here, Docker would write what the kernel still holds of the archive to the
  # disk before the container counts as stopped: another 12 to 17 s for a 20 GB archive.
  rm -f "$data/$theme.pmtiles"
fi
t3=$(now)
awk -v a="$t0" -v b="$t1" -v c="$t2" -v d="$t3" \
  'BEGIN { printf "timings: download %.1fs, tiles %.1fs, upload %.1fs, total %.1fs\n", b - a, c - b, d - c, d - a }'
