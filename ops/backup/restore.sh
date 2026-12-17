#!/usr/bin/env bash
# Restores msgproxy's database from its backups, on the host that runs compose.prod.yaml.
# docs/operations.md, "Backups and restore".
#
#   ops/backup/restore.sh --key backup-private.asc                 # up to the newest WAL
#   ops/backup/restore.sh --key backup-private.asc --to 2026-12-17T08:30:00Z
#   ops/backup/restore.sh --key backup-private.asc --dump latest   # or a dump's name
#
# Options:
#   --key FILE      the private key the backups are encrypted to (its passphrase, if it has one,
#                   in WALG_PGP_KEY_PASSPHRASE)
#   --to TIME       restore the database as it was at TIME, in UTC (Dhaka is UTC+6)
#   --cluster ID    restore that cluster (`msgproxy-backup list`), not the one backed up last
#   --dump NAME     load a daily dump (`latest`, or a name from `msgproxy-backup list`) instead:
#                   for when the base backups or the WAL cannot be used
#   --no-copy       do not keep a copy of the current data directory first
#   -f FILE         the compose file (default compose.prod.yaml); repeat it for overrides
#   -y              do not ask
#
# What it does: stops msgproxy and the backup service, stops PostgreSQL, copies the data
# directory to a volume <project>_pgdata_before_restore_<time> (unless --no-copy), restores,
# starts PostgreSQL, runs `msgproxy after-restore --yes` (so that nothing that may have been sent
# after the backup is sent again), starts everything and takes a new base backup.
set -euo pipefail

compose_files=()
key=""
to=""
dump=""
cluster=""
copy=1
ask=1
while [ $# -gt 0 ]; do
	case "$1" in
	--key) key="${2:?--key needs a file}"; shift 2 ;;
	--to) to="${2:?--to needs a time}"; shift 2 ;;
	--dump) dump="${2:?--dump needs a name or latest}"; shift 2 ;;
	--cluster) cluster="${2:?--cluster needs an id}"; shift 2 ;;
	--no-copy) copy=""; shift ;;
	-f) compose_files+=(-f "${2:?-f needs a file}"); shift 2 ;;
	-y) ask=""; shift ;;
	-h | --help) sed -n '2,25p' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
	*) echo "unknown argument: $1 (see --help)" >&2; exit 2 ;;
	esac
done

say() { printf '\n== %s\n' "$*" >&2; }
die() { echo "error: $*" >&2; exit 1; }

[ -n "$key" ] || die "--key is required: the private key the backups are encrypted to"
[ -s "$key" ] || die "$key is empty or missing"
grep -q 'PRIVATE KEY BLOCK' "$key" || die "$key is not an armored private key"
[ -z "$to" ] || [ -z "$dump" ] || die "--to and --dump do not go together"
if [ -n "$to" ] && ! [[ "$to" =~ ^[0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9]{2}:[0-9]{2}:[0-9]{2}Z$ ]]; then
	die "--to is a UTC time such as 2026-12-17T08:30:00Z"
fi
key="$(cd "$(dirname "$key")" && pwd)/$(basename "$key")"

[ ${#compose_files[@]} -gt 0 ] || compose_files=(-f compose.prod.yaml)
dc() { docker compose "${compose_files[@]}" "$@"; }
# A one-off container of a service, with the private key in place of the public one:
#   with_key [--root] SERVICE COMMAND...
with_key() {
	local user=()
	if [ "$1" = --root ]; then
		user=(--user root)
		shift
	fi
	local service="$1"
	shift
	dc run --rm --no-deps -T "${user[@]}" \
		-v "$key:/etc/msgproxy-backup/private.asc:ro" \
		-e WALG_PGP_KEY_PATH=/etc/msgproxy-backup/private.asc \
		-e WALG_PGP_KEY_PASSPHRASE="${WALG_PGP_KEY_PASSPHRASE:-}" \
		"$service" "$@"
}

project="$(dc config | sed -n 's/^name: *//p' | head -n 1)"
[ -n "$project" ] || die "cannot read the compose project's name from ${compose_files[*]}"
volume="${project}_pgdata"

say "what is in the bucket"
with_key backup msgproxy-backup list

if [ -n "$dump" ]; then
	what="the dump $dump"
elif [ -n "$to" ]; then
	what="the database as it was at $to (UTC)"
else
	what="the database up to the newest archived WAL"
fi
echo >&2
echo "This replaces the database of $project (volume $volume) with $what." >&2
[ -z "$copy" ] || echo "The current data directory is copied first, to ${volume}_before_restore_<time>." >&2
echo "msgproxy is stopped until it is done." >&2
if [ -n "$ask" ]; then
	read -r -p "Type restore to go on: " answer
	[ "$answer" = restore ] || die "nothing was changed"
fi

saved=""
trap 'echo >&2; echo "restore FAILED: msgproxy stays stopped. Fix the cause and run this again${saved:+; the data directory as it was is in the volume $saved}." >&2' ERR

say "stopping msgproxy, the backup service and PostgreSQL"
dc stop msgproxy backup
dc stop postgres

if [ -n "$copy" ] && docker volume inspect "$volume" >/dev/null 2>&1; then
	saved="${volume}_before_restore_$(date -u +%Y%m%dT%H%M%SZ)"
	say "copying the current data directory to the volume $saved"
	docker volume create "$saved" >/dev/null
	dc run --rm --no-deps -T --entrypoint sh -v "$saved:/saved" postgres \
		-c 'cp -a /var/lib/postgresql/data/. /saved/'
fi

if [ -n "$dump" ]; then
	say "emptying the data directory; PostgreSQL makes a new, empty database"
	dc run --rm --no-deps -T --entrypoint sh postgres \
		-c 'find /var/lib/postgresql/data -mindepth 1 -maxdepth 1 -exec rm -rf {} +'
	dc up -d --wait postgres
	say "loading $dump"
	with_key backup msgproxy-backup restore-dump "$dump"
else
	say "restoring the base backup and replaying the WAL"
	with_key --root postgres msgproxy-backup restore-pitr --force ${to:+--to "$to"} \
		${cluster:+--cluster "$cluster"}
	dc up -d --wait postgres
fi

say "msgproxy after-restore: what may have been sent after the backup ends unknown"
dc run --rm --no-deps -T -e MSGPROXY_OPERATOR="${SUDO_USER:-${USER:-restore.sh}}" msgproxy after-restore --yes

say "starting everything"
dc up -d

say "a new base backup, the first of the restored database"
dc exec -T backup msgproxy-backup now

cat >&2 <<'EOF'

Restored. Still to do (docs/operations.md, "Backups and restore"):
  - payments made after the newest payment shown above: check them with SSLCommerz and Stripe
  - redo what was done after the backup: keys revoked, tenants suspended, deletions asked for
  - tell the tenants which hours were lost: keys made then are gone, and messages queued then
    ended as unknown (each tenant's webhook got message.unknown)
  - delete the copy of the old data directory once you no longer need it:
      docker volume ls | grep before_restore
EOF
