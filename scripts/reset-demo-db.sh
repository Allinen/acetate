#!/usr/bin/env bash
# Builds the demo library for screenshots and UI testing: (re)creates a disposable demo
# database (default: acetate_demo_dev), creates admin / adminadmin, imports generated demo
# audio (from scripts/make-demo-library.py if missing), and seeds rich showcase data via
# scripts/seed-demo-data.py.
#
#   scripts/reset-demo-db.sh                                 # full 1000-track acetate_demo_dev
#   scripts/reset-demo-db.sh --tracks 30 --db acetate_demo_test
#   scripts/reset-demo-db.sh --no-seed                       # skip seed-demo-data.py
#
# Options:
#   --tracks N        Number of base library tracks to generate (default: 1000)
#   --db NAME         Target database name, must match *_dev|*_test|*_scratch (default: acetate_demo_dev)
#   --audio-dir DIR   Folder for generated base audio (default: demo-audio for default db+tracks,
#                     else /tmp/acetate-demo-audio-<db>-<tracks>)
#   --data-dir DIR    Blob store folder (default: ./demo-data for acetate_demo_dev,
#                     else /tmp/acetate-demo-data-<db>)
#   --no-seed         Do not run scripts/seed-demo-data.py after base ingest
#
# Then run the server on it:
#
#   DATABASE_URL=postgres://acetate:acetate@127.0.0.1:5432/acetate_demo_dev \
#   ACETATE_DATA_DIR=./demo-data cargo run -- serve
#
# The database is dropped even while sessions are connected (a running server's included).
set -euo pipefail

cd "$(dirname "$0")/.."

tracks=1000
db=acetate_demo_dev
audio_dir=""
data_dir=""
run_seed=true

while [[ $# -gt 0 ]]; do
    case "$1" in
        --tracks)
            tracks="${2:?--tracks needs a number}"
            shift 2
            ;;
        --db)
            db="${2:?--db needs a database name}"
            shift 2
            ;;
        --audio-dir)
            audio_dir="${2:?--audio-dir needs a path}"
            shift 2
            ;;
        --data-dir)
            data_dir="${2:?--data-dir needs a path}"
            shift 2
            ;;
        --no-seed)
            run_seed=false
            shift
            ;;
        -h|--help)
            sed -n '2,25p' "$0" | sed 's/^# \{0,1\}//'
            exit 0
            ;;
        *)
            echo "unknown option: $1" >&2
            exit 2
            ;;
    esac
done

if [[ ! "$tracks" =~ ^[0-9]+$ || "$tracks" -lt 1 ]]; then
    echo "invalid --tracks value: $tracks" >&2
    exit 2
fi

if [[ ! "$db" =~ ^[A-Za-z0-9_]+$ ]]; then
    echo "refusing database '$db': invalid identifier characters" >&2
    exit 1
fi

case "$db" in
    *_dev|*_test|*_scratch) ;;
    *)
        echo "refusing to reset '$db': only databases named *_dev, *_test or *_scratch" >&2
        exit 1
        ;;
esac

if [[ -z "$audio_dir" ]]; then
    if [[ "$db" == "acetate_demo_dev" && "$tracks" -eq 1000 ]]; then
        audio_dir="demo-audio"
    else
        audio_dir="/tmp/acetate-demo-audio-${db}-${tracks}"
    fi
fi

if [[ -z "$data_dir" ]]; then
    if [[ "$db" == "acetate_demo_dev" ]]; then
        data_dir="./demo-data"
    else
        data_dir="/tmp/acetate-demo-data-${db}"
    fi
fi

export DATABASE_URL="postgres://acetate:acetate@127.0.0.1:5432/$db"
export ACETATE_DATA_DIR="$data_dir"
# Prevent optional .env volume/cache overrides from leaking into the demo run.
export ACETATE_VOLUMES=""
export ACETATE_CACHE_DIR=""
export ACETATE_PRINT_WORKERS=0

mkdir -p "$data_dir"

if [[ ! -d "$audio_dir" ]]; then
    echo "generating $tracks base demo tracks in $audio_dir..."
    scripts/make-demo-library.py --tracks "$tracks" --out "$audio_dir"
fi

# Built from .sqlx/: the demo database doesn't have the tables to check the queries yet.
SQLX_OFFLINE=true cargo build -q

echo "recreating database '$db'..."
docker compose exec -T postgres psql -q -v ON_ERROR_STOP=1 -U acetate -d postgres <<SQL
SET client_min_messages = warning;
DROP DATABASE IF EXISTS $db WITH (FORCE);
CREATE DATABASE $db;
SQL

# Every acetate command applies the migrations first, so this one also creates the tables.
echo "creating user 'admin' (password 'adminadmin')..."
printf 'adminadmin\n' | ./target/debug/acetate user create admin --group admin --password-stdin

echo "importing $audio_dir..."
./target/debug/acetate ingest "$audio_dir" --layout tags --origin demo

# Where the files came from shows in the app (e.g. on the Review page): a neutral path
# instead of this checkout's, for screenshots.
audio_abs="$(realpath -m "$audio_dir")"
audio_sql="${audio_abs//\'/\'\'}"
docker compose exec -T postgres psql -q -U acetate -d "$db" -c \
    "UPDATE files SET imported_from = replace(imported_from, '$audio_sql/', '/music/')"

if $run_seed; then
    echo "seeding demo showcase data..."
    scripts/seed-demo-data.py --database-url "$DATABASE_URL" --data-dir "$ACETATE_DATA_DIR"
fi

echo "done."
