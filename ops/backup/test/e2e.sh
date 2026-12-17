#!/usr/bin/env bash
# Backups and restores, end to end, with compose.prod.yaml and a local S3 server (moto):
#   the first backup; a restore up to a time T (later data gone, a message queued at T ends
#   unknown); a restore from the newest dump (a new cluster, in its own folder); the weekly
#   test restore; the retention; and what the backup service records for the Console, and a
#   backup asked for there.
#
#   pipx install 'moto[server]'                   # moto_server on PATH
#   MSGPROXY_IMAGE=msgproxy:dev ops/backup/test/e2e.sh
#
# Needs Docker with compose, gpg and moto_server. Uses the compose project msgproxy-e2e and
# the port S3_PORT (9000) on the host; removes both when it ends.
#
# Against a real S3-compatible service instead of moto (an existing bucket; the run uses a
# folder of its own under E2E_S3_PREFIX, e2e-<time>, and deletes it at the end):
#   E2E_S3_PREFIX=s3://<bucket>/<folder> E2E_S3_ENDPOINT=https://<host> E2E_S3_REGION=<region> \
#   E2E_S3_ACCESS_KEY_ID=... E2E_S3_SECRET_ACCESS_KEY=... ops/backup/test/e2e.sh
# E2E_COMPOSE_FILE adds a compose file of your own (a proxy, a CA certificate).
set -euo pipefail

repo="$(cd "$(dirname "$0")/../../.." && pwd)"
port="${S3_PORT:-9000}"
work="$(mktemp -d)"
export COMPOSE_PROJECT_NAME=msgproxy-e2e
export WALG_PGP_KEY_PASSPHRASE=e2e-passphrase
export USER=e2e
F=(-f "$work/compose.prod.yaml" -f "$work/compose.test.yaml")
[ -z "${E2E_COMPOSE_FILE:-}" ] || F+=(-f "$E2E_COMPOSE_FILE")
C=(docker compose "${F[@]}")
if [ -n "${E2E_S3_PREFIX:-}" ]; then
	prefix="${E2E_S3_PREFIX%/}/e2e-$(date -u +%Y%m%dT%H%M%SZ)"
	endpoint="${E2E_S3_ENDPOINT:?E2E_S3_ENDPOINT}"
	: "${E2E_S3_ACCESS_KEY_ID:?E2E_S3_ACCESS_KEY_ID}" "${E2E_S3_SECRET_ACCESS_KEY:?E2E_S3_SECRET_ACCESS_KEY}"
else
	prefix=s3://msgproxy-backups/e2e
	endpoint="http://objstore:$port"
fi

step() { printf '\n### %s\n' "$*"; }
fail() {
	echo "FAILED: $*" >&2
	exit 1
}
psql_() { "${C[@]}" exec -T postgres psql -U msgproxy -d msgproxy -XAtq -c "$1"; }
# shellcheck disable=SC2016 # expanded by the shell in the container
cluster() { "${C[@]}" exec -T postgres sh -c 'pg_controldata "$PGDATA"' | sed -n 's/^Database system identifier: *//p'; }
tenants() { psql_ "SELECT string_agg(name, ',' ORDER BY name) FROM tenants"; }
backup() { "${C[@]}" exec -T backup msgproxy-backup "$@"; }
# Waits up to 10 minutes (a slow bucket) until the SQL query answers t.
until_true() {
	for _ in $(seq 300); do
		[ "$(psql_ "$1" 2>/dev/null)" = t ] && return 0
		sleep 2
	done
	return 1
}
with_private_key() {
	"${C[@]}" run --rm --no-deps -T -v "$work/backup-private.asc:/etc/msgproxy-backup/private.asc:ro" \
		-e WALG_PGP_KEY_PATH=/etc/msgproxy-backup/private.asc -e WALG_PGP_KEY_PASSPHRASE \
		backup msgproxy-backup "$@"
}
# shellcheck disable=SC2016 # expanded by the shell in the container
in_bucket() { "${C[@]}" exec -T backup sh -c 'WALG_S3_PREFIX="$WALG_S3_PREFIX/$0" wal-g st ls' "$1" 2>/dev/null; }

cleanup() {
	status=$?
	if [ $status -ne 0 ]; then
		"${C[@]}" logs --tail 80 postgres backup 2>&1 | grep -v '^[a-z-]* *| INFO:' >&2 || true
		for log in "$work"/*.log; do
			[ -e "$log" ] || continue
			echo "--- $log" >&2
			tail -n 40 "$log" >&2
		done
	fi
	set +e
	[ -z "${moto:-}" ] || kill "$moto" 2>/dev/null
	if [ -n "${E2E_S3_PREFIX:-}" ] && [ -e "$work/.env" ]; then
		"${C[@]}" stop >/dev/null 2>&1 # postgres archives no more WAL into the folder
		# shellcheck disable=SC2016 # expanded by the shell in the container
		"${C[@]}" run --rm --no-deps -T backup sh -c 'for d in clusters/ dumps/; do wal-g st rm "$d"; done' \
			>/dev/null 2>&1 || echo "could not delete everything in $prefix" >&2
	fi
	"${C[@]}" down -v >/dev/null 2>&1
	docker volume ls -q | grep "^${COMPOSE_PROJECT_NAME}_pgdata_before_restore_" | xargs -r docker volume rm >/dev/null
	rm -rf "$work"
	exit $status
}
trap cleanup EXIT

step "set up in $work"
cp "$repo/compose.prod.yaml" "$work/"
cp "$(dirname "$0")/compose.test.yaml" "$work/"
mkdir -p "$work/ops"
cp -R "$repo/ops/backup" "$work/ops/"
cp "$repo/config.minimal.toml" "$work/config.toml"
chmod 644 "$work/config.toml"
export GNUPGHOME="$work/gnupg"
mkdir -m 700 "$GNUPGHOME"
gpg --batch --quiet --passphrase "$WALG_PGP_KEY_PASSPHRASE" \
	--quick-gen-key 'msgproxy e2e backups' rsa4096 encr never
gpg --armor --export 'msgproxy e2e backups' >"$work/backup-public.asc"
gpg --batch --pinentry-mode loopback --passphrase "$WALG_PGP_KEY_PASSPHRASE" --armor \
	--export-secret-keys 'msgproxy e2e backups' >"$work/backup-private.asc"
chmod 644 "$work/backup-public.asc" "$work/backup-private.asc"
cat >"$work/.env" <<ENV
POSTGRES_PASSWORD=e2e$(od -An -N8 -tx1 /dev/urandom | tr -d ' \n')
BACKUP_S3_PREFIX=$prefix
BACKUP_S3_ENDPOINT=$endpoint
BACKUP_S3_REGION=${E2E_S3_REGION:-us-east-1}
BACKUP_S3_ACCESS_KEY_ID=${E2E_S3_ACCESS_KEY_ID:-e2e}
BACKUP_S3_SECRET_ACCESS_KEY=${E2E_S3_SECRET_ACCESS_KEY:-e2e}
BACKUP_PGP_PUBLIC_KEY_FILE=./backup-public.asc
BACKUP_ARCHIVE_TIMEOUT=5
ENV
if [ -z "${E2E_S3_PREFIX:-}" ]; then
	moto_server -H 0.0.0.0 -p "$port" >"$work/moto.log" 2>&1 &
	moto=$!
	for _ in $(seq 50); do curl -sf "http://127.0.0.1:$port/" >/dev/null && break; sleep 0.2; done
	curl -sf -X PUT "http://127.0.0.1:$port/msgproxy-backups" >/dev/null || fail "cannot create the bucket"
fi
echo "bucket: $prefix at $endpoint"

step "start: the first base backup and dump are taken at once"
"${C[@]}" up -d --wait >/dev/null
until_true "SELECT count(*) > 0 FROM backup_runs" || fail "no backup recorded within 10 minutes"
backup check
c1="$(cluster)"
echo "cluster $c1"
grep -q base_ <<<"$(in_bucket "clusters/$c1/basebackups_005/")" || fail "no base backup in clusters/$c1"
grep -q 'msgproxy-.*\.dump' <<<"$(in_bucket dumps/)" || fail "no dump"
[ "$(psql_ "SELECT bucket || ' ' || keep_days || ' ' || verify_possible FROM backup_service")" = \
	"$prefix 7 false" ] || fail "the backup service did not record its setup"
[ "$(psql_ "SELECT count(*) FROM backup_runs WHERE kind = 'backup' AND ok AND cluster = '$c1'
            AND base_name LIKE 'base_%' AND dump_name LIKE 'msgproxy-%.dump' AND dump_bytes > 0
            AND detail IS NULL")" = 1 ] || fail "the first backup is not recorded: $(psql_ 'TABLE backup_runs')"

step "a backup asked for in the Console (a row in backup_requests) is taken"
psql_ "INSERT INTO backup_requests (requested_at, requested_by_name) VALUES (now(), 'e2e')"
until_true 'SELECT finished_at IS NOT NULL FROM backup_requests' || true
[ "$(psql_ "SELECT ok AND run_id = (SELECT max(id) FROM backup_runs) FROM backup_requests")" = t ] ||
	fail "the backup asked for was not taken: $(psql_ 'TABLE backup_requests')"
[ "$(psql_ "SELECT count(*) FROM backup_runs WHERE kind = 'backup' AND ok")" = 2 ] ||
	fail "no second backup: $(psql_ 'TABLE backup_runs')"

step "data before T; T; data after T"
"${C[@]}" exec -T msgproxy msgproxy tenant create before-t >/dev/null
tid="$(psql_ "SELECT id FROM tenants WHERE name = 'before-t'")"
psql_ "INSERT INTO messages (id, tenant_id, request_hash, recipient, body, status, expires_at)
       VALUES (gen_random_uuid(), '$tid', '\\x00', '8801711111111', 'queued at T', 'queued',
               now() + interval '1 hour')"
sleep 8
t="$(date -u +%Y-%m-%dT%H:%M:%SZ)"
sleep 3
"${C[@]}" exec -T msgproxy msgproxy tenant create after-t >/dev/null
# It went out after T: the restored database will not know.
psql_ "UPDATE messages SET status = 'sent' WHERE body = 'queued at T'"
psql_ "SELECT pg_switch_wal()" >/dev/null
sleep 8
echo "T = $t; tenants now: $(tenants)"

step "restore up to T"
"$work/ops/backup/restore.sh" --key "$work/backup-private.asc" --to "$t" "${F[@]}" -y \
	>"$work/pitr.log" 2>&1 || fail "restore.sh --to"
[ "$(tenants)" = before-t ] || fail "tenants after the restore: $(tenants)"
[ "$(psql_ "SELECT status FROM messages WHERE body = 'queued at T'")" = unknown ] ||
	fail "the message queued at T is not unknown"
[ "$(cluster)" = "$c1" ] || fail "a restore up to T changed the cluster"
[ "$(psql_ "SELECT actor_name FROM audit_log WHERE action = 'database.after_restore'")" = e2e ] ||
	fail "after-restore is not in the audit log"
[ "$(psql_ "SELECT detail->'per_tenant'->>'$tid' FROM audit_log WHERE action = 'database.after_restore'")" = 1 ] ||
	fail "after-restore does not name the workspace whose message ended unknown"
grep -q "^${COMPOSE_PROJECT_NAME}_pgdata_before_restore_" <<<"$(docker volume ls -q)" ||
	fail "no copy of the data directory as it was"
backup check
# The backup after the restore is recorded in the restored database.
[ "$(psql_ "SELECT ok FROM backup_runs ORDER BY id DESC LIMIT 1")" = t ] ||
	fail "the backup after the restore is not recorded: $(psql_ 'TABLE backup_runs')"
echo "tenants: $(tenants); the message queued at T: unknown"

step "restore from the newest dump: a new cluster in its own folder"
"${C[@]}" exec -T msgproxy msgproxy tenant create after-pitr >/dev/null
backup now >/dev/null 2>&1
"$work/ops/backup/restore.sh" --key "$work/backup-private.asc" --dump latest --no-copy "${F[@]}" -y \
	>"$work/dump.log" 2>&1 || fail "restore.sh --dump"
[ "$(tenants)" = after-pitr,before-t ] || fail "tenants after loading the dump: $(tenants)"
c2="$(cluster)"
[ "$c2" != "$c1" ] || fail "loading a dump kept the cluster"
psql_ "SELECT pg_switch_wal()" >/dev/null
sleep 8
[ "$(psql_ 'SELECT failed_count FROM pg_stat_archiver')" = 0 ] || fail "WAL archiving fails"
backup check
grep -q base_ <<<"$(in_bucket "clusters/$c1/basebackups_005/")" || fail "the old cluster's backups are gone"
echo "cluster $c2; the old one, $c1, is kept"

step "the weekly test restore"
with_private_key verify >"$work/verify.log" 2>&1 || fail "verify"
grep -q 'restored: migration .*, 2 tenant(s)' "$work/verify.log" || fail "verify restored something else"
grep 'msgproxy-backup: \(restored\|test restore passed\)' "$work/verify.log"
[ "$(psql_ "SELECT ok FROM backup_runs WHERE kind = 'verify' AND detail LIKE 'restored: %, 2 tenant(s)%'
            AND dump_name IS NOT NULL")" = t ] || fail "the test restore is not recorded: $(psql_ 'TABLE backup_runs')"

step "a backup that fails is recorded with what failed"
"${C[@]}" exec -T -e AWS_ENDPOINT=http://objstore:1 -e WALG_S3_MAX_RETRIES=0 backup msgproxy-backup now >"$work/failed.log" 2>&1 &&
	fail "a backup to an unreachable bucket succeeded"
[ "$(psql_ "SELECT ok::text || ': ' || detail FROM backup_runs ORDER BY id DESC LIMIT 1")" = \
	"false: the base backup failed" ] || fail "the failed backup is recorded as: $(psql_ 'TABLE backup_runs')"
grep 'backup FAILED' "$work/failed.log"

step "the retention (everything before now is past it)"
before="$(in_bucket dumps/ | grep -o 'msgproxy-[0-9TZ]*\.dump' | sort -u)"
"${C[@]}" exec -T -e BACKUP_KEEP_DAYS=-1 backup msgproxy-backup now >"$work/prune.log" 2>&1 ||
	fail "backup with the retention"
! grep -q "$c1" <<<"$(in_bucket clusters/)" || fail "the old cluster was not deleted"
[ "$(in_bucket "clusters/$c2/basebackups_005/" | grep -c 'base_.*/')" = 1 ] ||
	fail "not exactly the newest base backup kept: $(in_bucket "clusters/$c2/basebackups_005/")"
# The dump this run made may go too (it is older than "now" once a second has passed).
for name in $before; do
	! grep -q "$name" <<<"$(in_bucket dumps/)" || fail "$name was not deleted"
done
backup check

printf '\nE2E PASSED\n'
