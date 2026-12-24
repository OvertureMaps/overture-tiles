#!/usr/bin/env bash
# Times overture-tiles and Planetiler on the same machine and data, and compares their output.
#
# Planetiler runs the way the production Batch jobs run it: the overture-tiles image and its run.sh in Docker,
# with no CPU limit and a 256000 MiB memory limit. (Production's release builds log 64 threads and a 187G max
# heap, which is what run.sh's -XX:MaxRAMPercentage=70 gives for that limit.) Its temp files stay in the
# container's writable layer, so they land under Docker's data root, as on the Batch hosts.
#
# Needs Linux, Docker, root and internet access. On Amazon Linux it installs the build tools it uses.
#
#   sudo tools/bench.sh --release 2026-10-21.0 [options]
#
#   --release ID       Overture release to tile (required)
#   --theme NAME       theme to tile: addresses, base, buildings, divisions (default), places or transportation
#   --work DIR         data, builds and output (default: /docker/tilegen-work)
#   --runs N           how many times to time overture-tiles (default: 3)
#   --bbox W,S,E,N     only tile this area, cut with the image's bbox.sh, for quick tests
#   --memory LIMIT     Planetiler container memory limit (default: 256000m)
#   --cpus N           Planetiler container CPU limit (default: none, as in production)
#   --image IMAGE      Planetiler image (default: ghcr.io/overturemaps/overture-tiles:latest)
#   --skip-planetiler  only build and time overture-tiles
#   --results S3URI    also copy the results to S3URI/<run id>/
#
# Results go to <work>/results/<run id>: summary.txt, system.txt, every log, and CPU, memory and disk activity
# (sampled every second for overture-tiles and every 5 seconds for Planetiler).
set -euo pipefail

release='' theme=divisions work=/docker/tilegen-work runs=3 bbox='' memory=256000m cpus=''
image=ghcr.io/overturemaps/overture-tiles:latest skip_planetiler=false results=''
while [ $# -gt 0 ]; do
  case "$1" in
    --release) release=$2 ;;
    --theme) theme=$2 ;;
    --work) work=$2 ;;
    --runs) runs=$2 ;;
    --bbox) bbox=$2 ;;
    --memory) memory=$2 ;;
    --cpus) cpus=$2 ;;
    --image) image=$2 ;;
    --results) results=${2%/} ;;
    --skip-planetiler) skip_planetiler=true; shift; continue ;;
    -h | --help) awk 'NR > 1 && /^#/ { sub(/^# ?/, ""); print; next } NR > 1 { exit }' "$0"; exit 0 ;;
    *) echo "unknown option: $1 (see --help)" >&2; exit 1 ;;
  esac
  shift 2
done
[ -n "$release" ] || { echo "--release is required (see --help)" >&2; exit 1; }
[ "$(id -u)" -eq 0 ] || { echo "run as root" >&2; exit 1; }

src="$(cd "$(dirname "$0")/.." && pwd)"
run_id="$(date -u +%Y%m%dT%H%M%SZ)-$theme${bbox:+-bbox}"
res="$work/results/$run_id"
data="$work/data/$release${bbox:+-$bbox}"
out="$work/out"
mkdir -p "$res" "$data" "$out"
exec > >(tee -a "$res/bench.log") 2>&1
export AWS_REGION="${AWS_REGION:-us-west-2}"

log() { echo "[$(date -u +%H:%M:%S)] $*"; }

# monitor start NAME SECONDS | monitor stop: samples CPU, memory and disk activity while a step runs
monitor() {
  if [ "$1" = start ]; then
    if command -v sar > /dev/null; then
      sar -u -r "$3" > "$res/$2.sar.txt" 2>&1 &
      echo $! >> "$res/.monitors"
    fi
    if command -v iostat > /dev/null; then
      iostat -dxm "$3" > "$res/$2.iostat.txt" 2>&1 &
      echo $! >> "$res/.monitors"
    fi
  elif [ -f "$res/.monitors" ]; then
    while read -r pid; do kill "$pid" 2> /dev/null || true; done < "$res/.monitors"
    rm -f "$res/.monitors"
  fi
}

finish() {
  monitor stop
  if [ -n "$results" ]; then
    log "copying results to $results/$run_id/"
    aws s3 cp --recursive --only-show-errors "$res" "$results/$run_id/" || log "copying results failed"
  fi
  log "results in $res"
}
trap finish EXIT

# imds PATH: EC2 instance metadata (IMDSv2), fails off EC2
imds() {
  local token
  token=$(curl -sf -m 2 -X PUT http://169.254.169.254/latest/api/token -H 'X-aws-ec2-metadata-token-ttl-seconds: 60') &&
    curl -sf -m 2 -H "X-aws-ec2-metadata-token: $token" "http://169.254.169.254/latest/meta-data/$1"
}

# ---- tools and build ----
if command -v dnf > /dev/null; then
  log "installing build tools"
  dnf install -y -q bzip2 cmake gcc gcc-c++ git make patch tar gzip time sysstat > /dev/null
fi
for cmd in docker curl cc c++ cmake make patch bzip2; do
  command -v "$cmd" > /dev/null || { log "missing $cmd"; exit 1; }
done
[ -x /usr/bin/time ] || { log "missing GNU time (/usr/bin/time)"; exit 1; }
[ -z "$results" ] || command -v aws > /dev/null || { log "missing the AWS CLI, needed for --results"; exit 1; }

export RUSTUP_HOME="$work/rustup" CARGO_HOME="$work/cargo"
cargo="$CARGO_HOME/bin/cargo"
if [ ! -x "$cargo" ]; then
  log "installing Rust"
  curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y -q --profile minimal --no-modify-path > /dev/null
fi
export PATH="$CARGO_HOME/bin:$PATH"

geos="$work/geos"
if [ ! -f "$geos/lib/libgeos.a" ]; then
  log "building patched GEOS"
  JOBS="$(nproc)" "$src/tools/build-geos.sh" "$geos" > "$res/build-geos.log" 2>&1 || { tail -30 "$res/build-geos.log"; exit 1; }
fi
log "building overture-tiles"
export GEOS_LIB_DIR="$geos/lib" GEOS_VERSION=3.15.0 CARGO_TARGET_DIR="$work/target"
(cd "$src" && "$cargo" build --release --locked) > "$res/build.log" 2>&1 || { tail -30 "$res/build.log"; exit 1; }
bin="$CARGO_TARGET_DIR/release/overture-tiles"

log "pulling $image"
docker pull -q "$image" > /dev/null
digest=$(docker image inspect --format '{{index .RepoDigests 0}}' "$image")

{
  echo "run: $run_id"
  echo "release: $release, theme: $theme${bbox:+, bbox: $bbox}"
  echo "instance type: $(imds instance-type || echo unknown)"
  echo "cpus: $(nproc)"
  echo "memory: $(awk '/MemTotal/ { printf "%.0f GiB", $2 / 1048576 }' /proc/meminfo)"
  echo "kernel: $(uname -r)"
  echo "docker: $(docker version --format '{{.Server.Version}}'), data root $(docker info --format '{{.DockerRootDir}}')"
  echo "work dir: $(df -h --output=source,fstype,size,avail "$work" | tail -1)"
  echo "planetiler: $digest, memory limit $memory, cpu limit ${cpus:-none}"
  echo "overture-tiles: $(cat "$src/BUNDLE_INFO" 2> /dev/null || git -C "$src" describe --always --dirty 2> /dev/null || echo unknown), $("$CARGO_HOME/bin/rustc" --version)"
  echo
  lsblk -o NAME,SIZE,TYPE,FSTYPE,MOUNTPOINTS 2> /dev/null || true
} > "$res/system.txt"
cat "$res/system.txt"

# ---- input ----
if compgen -G "$data/theme=$theme/type=*/*.parquet" > /dev/null; then
  log "using the data already in $data"
elif [ -n "$bbox" ]; then
  log "cutting $theme to $bbox with the image's bbox.sh"
  docker run --rm -v "$data:/data" --entrypoint bash "$image" \
    /bbox.sh "$release" "$bbox" "$theme" /data s3://overturemaps-us-west-2/release us-west-2 > "$res/download.log" 2>&1
else
  log "downloading $theme with run.sh's s5cmd command"
  docker run --rm -v "$data:/data" -e AWS_REGION=us-west-2 --entrypoint s5cmd "$image" \
    --no-sign-request sync "s3://overturemaps-us-west-2/release/$release/theme=$theme/*" "/data/theme=$theme" \
    > "$res/download.log" 2>&1
fi
log "input: $(du -sh "$data" | cut -f1)"

# ---- overture-tiles ----
for i in $(seq "$runs"); do
  log "overture-tiles, run $i of $runs"
  rm -f "$out/ours.pmtiles"
  monitor start "ours-$i" 1
  /usr/bin/time -v "$bin" build --verbose --theme "$theme" --data "$data" --output "$out/ours.pmtiles" > "$res/ours-$i.log" 2>&1
  monitor stop
  grep -E "^total|Elapsed \(wall|Maximum resident" "$res/ours-$i.log" | sed -E 's/^[[:space:]]*/    /' || true
done

# ---- Planetiler ----
elapsed=0
if ! $skip_planetiler; then
  name=tilegen-bench-planetiler
  docker rm -f "$name" > /dev/null 2>&1 || true
  args=(--name "$name" --memory "$memory" -e "THEME=$theme" -e "RELEASE=$release" -e OUTPUT=s3://unused/ -e SKIP_UPLOAD=true)
  [ -z "$cpus" ] || args+=(--cpus "$cpus")
  [ -z "$bbox" ] || args+=(-e "BBOX=$bbox")
  log "Planetiler (run.sh in $image)"
  monitor start planetiler 5
  start=$(date +%s)
  status=0
  docker run "${args[@]}" "$image" > "$res/planetiler.log" 2>&1 || status=$?
  elapsed=$(($(date +%s) - start))
  monitor stop
  if [ "$status" -ne 0 ]; then
    log "Planetiler failed with status $status"
    tail -20 "$res/planetiler.log"
    exit 1
  fi
  rm -f "$out/planetiler.pmtiles"
  docker cp -q "$name:/data/$theme.pmtiles" "$out/planetiler.pmtiles"
  docker rm "$name" > /dev/null
  log "comparing"
  "$bin" compare "$out/ours.pmtiles" "$out/planetiler.pmtiles" --max-report 40 > "$res/compare.txt" 2>&1 || true
fi

# ---- summary ----
plain() { sed -E 's/\x1b\[[0-9;]*m//g' "$res/planetiler.log"; }
{
  echo "release $release, theme $theme${bbox:+, bbox $bbox}; $(sed -n 's/^instance type: //p' "$res/system.txt"), $(nproc) CPUs"
  echo "input: $(du -sh "$data" | cut -f1)"
  echo
  echo "overture-tiles, $runs runs:"
  for i in $(seq "$runs"); do
    wall=$(sed -nE 's/^[[:space:]]*Elapsed \(wall clock\) time \(h:mm:ss or m:ss\): //p' "$res/ours-$i.log")
    rss=$(awk -F': ' '/Maximum resident set size/ { printf "%.1f GB", $2 / 1048576 }' "$res/ours-$i.log")
    echo "  run $i: $wall wall clock, peak RSS $rss"
  done
  echo "  output: $(stat -c %s "$out/ours.pmtiles") bytes"
  if ! $skip_planetiler; then
    echo
    echo "Planetiler: container wall clock $((elapsed / 60))m$((elapsed % 60))s, including run.sh's download"
    plain | grep -oE "argument: threads=[0-9]+" | head -1 | sed 's/^argument: /  /' || true
    plain | grep -E "\] - [[:space:]]*(overall|overture|sort|archive) +[0-9]+[hms0-9]* " | sed -E 's/^.* - [[:space:]]*/  /' || true
    plain | grep -E "\] - [[:space:]]*(features|archive)[[:space:]]+[0-9.]+[kMGT]?B$" | sed -E 's/^.* - [[:space:]]*/  /; s/\t/ /' || true
    echo "  output: $(stat -c %s "$out/planetiler.pmtiles") bytes"
    echo
    echo "comparison (decompressed tiles):"
    grep -E "only in|common tiles|same shapes" "$res/compare.txt" | sed 's/^[[:space:]]*/  /' || true
  fi
} > "$res/summary.txt"
echo
cat "$res/summary.txt"
