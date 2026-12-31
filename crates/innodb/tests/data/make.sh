#!/bin/bash
# make.sh CONTAINER DATADIR: makes formats.ibd.z and formats.tsv.z with a MySQL 9.7.4 of its own that may be stopped.
set -e
cd "$(dirname "$0")"
run() { docker exec -i "$1" mysql -uroot --default-character-set=utf8mb4 --batch -N; }
run "$1" < formats.sql
run "$1" < select.sql | python3 -c 'import sys, zlib; sys.stdout.buffer.write(zlib.compress(sys.stdin.buffer.read(), 9))' > formats.tsv.z
docker stop -t 60 "$1"
python3 -c 'import sys, zlib; sys.stdout.buffer.write(zlib.compress(sys.stdin.buffer.read(), 9))' < "$2/formats.ibd" > formats.ibd.z
