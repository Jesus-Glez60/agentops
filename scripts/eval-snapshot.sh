#!/usr/bin/env bash
# Runs the work-time and prompt-time recall evals against a frozen graph
# snapshot (H7 step 0), so new memories can't move the gate. Each run is a
# fresh CLI process with recall by meaning (--embed), as the server
# resolves cues; a run passes only if every run gives the same per-case
# result.
#
#   scripts/eval-snapshot.sh --snapshot FILE --repo-key KEY --cases DIR \
#       --src DIR --out DIR [--runs 3] [--personal-repo KEY]
#
#   --snapshot  pg_dump -Fc of one repo's graph (ids as in production)
#   --repo-key  the repo key stored in the snapshot (the --path directory is
#               named after it: recall drops query words found in it)
#   --cases     directory holding work-recall-eval.jsonl and recall-eval.jsonl
#   --src       source tree to build the CLI from (e.g. `git archive` of a commit)
#   --out       where each run's results go (one directory per run)
#   --personal-repo  the personal repo (e.g. personal--u1) the snapshot also
#               holds snippets for; the work eval's snippet cases (H7b) are
#               scored on it, apart from the repo cases
#
# Environment: EVAL_PG_PASSWORD (required) is the scratch database's
# password. EVAL_PG_IMAGE, EVAL_RUST_IMAGE, EVAL_FASTEMBED_VOLUME and
# EVAL_CARGO_VOLUME override the images and volumes below. Nothing here
# reads AGENTOPS_DATABASE_URL: each eval gets a URL for the scratch
# container this script starts, and nothing else.
set -euo pipefail

runs=3
while (( $# )); do
  case $1 in
    --snapshot) snapshot=$2; shift 2 ;;
    --repo-key) repo_key=$2; shift 2 ;;
    --cases) cases=$2; shift 2 ;;
    --src) src=$2; shift 2 ;;
    --out) out=$2; shift 2 ;;
    --runs) runs=$2; shift 2 ;;
    --personal-repo) personal_repo=$2; shift 2 ;;
    *) echo "unknown option: $1" >&2; exit 2 ;;
  esac
done
: "${snapshot:?--snapshot is required}" "${repo_key:?--repo-key is required}" "${cases:?--cases is required}" "${src:?--src is required}" "${out:?--out is required}"
: "${EVAL_PG_PASSWORD:?EVAL_PG_PASSWORD is required}"
for f in "$cases/work-recall-eval.jsonl" "$cases/recall-eval.jsonl" "$snapshot"; do [[ -f $f ]] || { echo "missing $f" >&2; exit 2; }; done

pg_image=${EVAL_PG_IMAGE:-pgvector/pgvector:pg16}
rust_image=${EVAL_RUST_IMAGE:-agentops-ci-rust}
fastembed=${EVAL_FASTEMBED_VOLUME:-agentops-ci-fastembed}
cargo_home=${EVAL_CARGO_VOLUME:-agentops-ci-cargo-home}
net=agentops-eval-net
pg=agentops-eval-pg
target=agentops-eval-target
uidgid="$(id -u):$(id -g)"

log() { echo "[eval-snapshot] $*" >&2; }
psql_q() { docker exec "$pg" psql -U postgres -v ON_ERROR_STOP=1 -At "$@"; }

mkdir -p "$out"
out=$(cd "$out" && pwd)
src=$(cd "$src" && pwd)
cases=$(cd "$cases" && pwd)

# 1. Build the CLI from --src.
docker volume create "$target" >/dev/null
docker run --rm -v "$target":/v "$rust_image" chown "$uidgid" /v
log "building agentops-cli from $src"
docker run --rm --user "$uidgid" -e HOME=/home/ci -e CARGO_HOME=/cargo-home -e CARGO_TARGET_DIR=/target \
  -v "$cargo_home":/cargo-home -v "$target":/target -v "$src":/src:ro -w /src \
  "$rust_image" cargo build --release --locked -p agentops-cli >&2

# 2. A scratch Postgres on its own network, holding the snapshot as a template.
docker network inspect "$net" >/dev/null 2>&1 || docker network create "$net" >/dev/null
docker rm -f "$pg" >/dev/null 2>&1 || true
docker run -d --name "$pg" --network "$net" --tmpfs /var/lib/postgresql/data \
  -e POSTGRES_PASSWORD="$EVAL_PG_PASSWORD" "$pg_image" >/dev/null
trap 'docker rm -f "$pg" >/dev/null 2>&1 || true' EXIT
for _ in $(seq 1 60); do docker exec "$pg" pg_isready -U postgres >/dev/null 2>&1 && break; sleep 1; done
psql_q -c "create database snap" >/dev/null
docker exec -i "$pg" pg_restore -U postgres -d snap --no-owner --exit-on-error < "$snapshot"

# 3. The snapshot holds the repo the cases ask about, and every target.
repos=$(psql_q -d snap -c "select string_agg(distinct repo, ',' order by repo) from nodes")
expected=$(printf '%s\n' "$repo_key" ${personal_repo:+"$personal_repo"} | sort | paste -sd, -)
[[ $repos == "$expected" ]] || { log "snapshot repos are '$repos', not '$expected'"; exit 1; }
targets=$(jq -r '.targets[]?' "$cases/work-recall-eval.jsonl" "$cases/recall-eval.jsonl" | sort -un | paste -sd, -)
missing=$(psql_q -d snap -c "select string_agg(t::text, ',') from unnest('{$targets}'::bigint[]) t where t not in (select id from nodes)")
[[ -z $missing ]] || { log "targets missing from the snapshot: $missing"; exit 1; }
log "snapshot: $(psql_q -d snap -c 'select count(*) from nodes') nodes; all $(tr ',' '\n' <<<"$targets" | wc -l) targets present"

# 4. Each run: a fresh copy (prompt-time recall records sessions), a fresh
# process per eval, the repo-key directory with the cases in it.
day=$(date -u +%F)
run_eval() { # db, run dir, eval subcommand
  local db=$1 dir=$2 cmd=$3
  timeout 900 docker run --rm --network "$net" --user "$uidgid" -e HOME=/home/ci \
    -e AGENTOPS_DATABASE_URL="postgres://postgres:$EVAL_PG_PASSWORD@$pg:5432/$db" \
    -e FASTEMBED_CACHE_DIR=/fastembed -e HF_HOME=/fastembed/hf \
    -v "$fastembed":/fastembed -v "$target":/target:ro -v "$dir":/run-dir -w "/run-dir/$repo_key" \
    "$rust_image" /target/release/agentops "$cmd" --path . --embed --repeat 1 ${personal_repo:+$( [[ $cmd == work-recall-eval ]] && echo --personal-repo "$personal_repo")} \
    >"$dir/$cmd.out" 2>"$dir/$cmd.err"
  if grep -q "dense recall" "$dir/$cmd.err"; then
    log "run $(basename "$dir"): $cmd fell back to keywords:"; grep "dense recall" "$dir/$cmd.err" >&2; exit 1
  fi
}
for i in $(seq 1 "$runs"); do
  dir="$out/run-$i"
  rm -rf "$dir"; mkdir -p "$dir/$repo_key/.context"
  cp "$cases/work-recall-eval.jsonl" "$cases/recall-eval.jsonl" "$dir/$repo_key/.context/"
  psql_q -c "create database run$i template snap" >/dev/null
  log "run $i"
  run_eval "run$i" "$dir" work-recall-eval
  run_eval "run$i" "$dir" recall-eval
  psql_q -c "drop database run$i" >/dev/null
  # Results are keyed by case; an eval writes one file per run.
  jq -c '[.cases[] | {case_id, first_hit_rank, hit}]' "$dir/$repo_key"/.context/work-recall-eval/cases-*.json >"$dir/work.json"
  jq -c '[(.snippet_cases // [])[] | {case_id, matched, hit, expect_none, false_positive}]' "$dir/$repo_key"/.context/work-recall-eval/cases-*.json >"$dir/snippets.json"
  jq -c '[.cases[] | {case_id, first_hit_rank, hit_type, deep_rank}]' "$dir/$repo_key"/.context/recall-eval/*.json >"$dir/prompt.json"
done
[[ $(date -u +%F) == "$day" ]] || { log "the UTC date changed during the runs; class rules depend on it, so rerun"; exit 1; }

# 5. Every run must agree, case by case.
for kind in work prompt snippets; do
  for i in $(seq 2 "$runs"); do
    cmp -s "$out/run-1/$kind.json" "$out/run-$i/$kind.json" || { log "$kind eval: run $i differs from run 1"; diff <(jq . "$out/run-1/$kind.json") <(jq . "$out/run-$i/$kind.json") >&2 || true; exit 1; }
  done
done
work_hits=$(jq '[.[] | select(.hit)] | length' "$out/run-1/work.json")
work_total=$(jq 'length' "$out/run-1/work.json")
prompt_line=$(grep -iE "hit rate|mrr" "$out/run-1/recall-eval.out" | head -2 | paste -sd' ' -)
snippet_line=$(jq -r 'if length == 0 then "" else " · snippet cases \([.[] | select(.expect_none | not) | select(.hit)] | length)/\([.[] | select(.expect_none | not)] | length), false positives \([.[] | select(.false_positive)] | length)/\([.[] | select(.expect_none)] | length)" end' "$out/run-1/snippets.json")
echo "snapshot $(sha256sum "$snapshot" | cut -c1-12) · $runs identical runs · work $work_hits/$work_total$snippet_line · prompt: $prompt_line"
