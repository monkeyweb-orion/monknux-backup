#!/usr/bin/env bash
# Test the package with restic, a simulated S3 service, and real databases: tests/test-backup.sh FILE.deb PART
# PART is `files`, `timeout`, `recovery`, or `databases`; the parts do not depend on each other.
# S3_SERVER=minio uses MinIO instead of the simulator (see tests/minio). `access` always needs it.
# Changes the system it runs on: use a disposable Debian 13 container, as root.
set -euo pipefail

DEB="$(realpath "${1:?usage: tests/test-backup.sh FILE.deb files|timeout|recovery|databases}")"
PART="${2:?usage: tests/test-backup.sh FILE.deb files|timeout|recovery|databases|access}"
BACKUP=/usr/libexec/monknux/monknux-backup
STATE=/var/lib/monknux/backup/state.json
DOCTOR=/usr/libexec/monknux/doctor.d/backup
fail() { echo "ERROR: $*" >&2; exit 1; }
step() { echo "== [${SECONDS}s] $*"; }
# Run a command that must end with this status; its output goes to /tmp/out
expect() {
    local want="$1" got=0
    shift
    "$@" > /tmp/out 2>&1 < /dev/null || got=$?
    [ "$got" = "$want" ] || { cat /tmp/out >&2; fail "exit status $got instead of $want: $*"; }
}
says() { grep -qF -- "$1" /tmp/out || { cat /tmp/out >&2; fail "missing in the output: $1"; }; }
# "ID=status" of each check for `monknuxctl doctor`, which runs the program without root and almost without environment
doctor() {
    expect 0 env -i PATH=/usr/local/bin:/usr/bin:/bin setpriv --reuid=65534 --regid=65534 --clear-groups "$DOCTOR"
    local got
    got="$(python3 -c 'import json, sys
d = json.load(sys.stdin)
assert d["schema_version"] == 1
print(*(c["id"] + "=" + c["status"] for c in d["checks"]))' < /tmp/out)"
    [ "$got" = "$*" ] || { cat /tmp/out >&2; fail "doctor checks: \"$got\" instead of \"$*\""; }
}

export DEBIAN_FRONTEND=noninteractive
PACKAGES=(restic ca-certificates python3-moto python3-flask python3-flask-cors)
[ "$PART" = files ] || PACKAGES+=(postgresql mariadb-server)
if ! dpkg -s "${PACKAGES[@]}" > /dev/null 2>&1; then
    apt-get update -qq
    apt-get install -y -qq --no-install-recommends "${PACKAGES[@]}" > /tmp/apt.log 2>&1 || { tail /tmp/apt.log; fail "apt-get"; }
fi
# monknux-base only exists in the Monknux OS repository
dpkg --force-depends -i "$DEB" > /dev/null
test "$("$BACKUP" --version)" = "monknux-backup $(dpkg-deb -f "$DEB" Version)" || fail "unexpected version"

# There is no systemd in the container: record the calls, and treat the services in /tmp/active as running
cat > /usr/local/bin/systemctl <<'EOF'
#!/bin/sh
echo "$*" >> /tmp/systemctl.log
case "$1" in
    is-active) grep -qx "$3" /tmp/active 2>/dev/null ;;
    is-enabled) grep -q '^enable ' /tmp/systemctl.log ;;
esac
EOF
chmod +x /usr/local/bin/systemctl
hash -r

if [ "${S3_SERVER:-moto}" = minio ]; then
    MINIO_ROOT_USER=TESTKEYID MINIO_ROOT_PASSWORD=TESTSECRETKEY \
        minio server --quiet --address 127.0.0.1:5000 /tmp/minio > /tmp/s3.log 2>&1 &
else
    python3 -c 'from moto.server import main; main(["-H", "127.0.0.1", "-p", "5000"])' > /tmp/s3.log 2>&1 &
fi
S3_PID=$!
HTTPS_PID=""
trap 'kill $S3_PID $HTTPS_PID 2>/dev/null || true' EXIT
for _ in $(seq 100); do
    python3 -c 'import socket; socket.create_connection(("127.0.0.1", 5000), 1)' 2>/dev/null && break
    sleep 0.2
done

python3 - <<'EOF'
import boto3
boto3.client("s3", endpoint_url="http://127.0.0.1:5000", region_name="us-east-1", aws_access_key_id="TESTKEYID",
             aws_secret_access_key="TESTSECRETKEY").create_bucket(Bucket="bucket")
EOF
printf '[default]\naws_access_key_id = TESTKEYID\naws_secret_access_key = TESTSECRETKEY\n' > /root/key
echo 'a-long-password-for-this-test' > /root/password
DEST=(--provider custom --endpoint http://127.0.0.1:5000 --bucket bucket --prefix srv1
    --credentials-file /root/key --password-file /root/password)
R=(env RESTIC_REPOSITORY=s3:http://127.0.0.1:5000/bucket/srv1 RESTIC_PASSWORD_FILE=/root/password
    AWS_SHARED_CREDENTIALS_FILE=/root/key AWS_DEFAULT_REGION=us-east-1 restic --no-cache)

test_files() {
    step "before the setup"
    expect 2 "$BACKUP" status
    expect 2 "$BACKUP" run
    doctor
    test ! -e /var/lib/monknux/backup || fail "the doctor checks created files"
    expect 1 "$BACKUP" setup "${DEST[@]}"          # without --recovery-saved
    test ! -e /etc/monknux-backup || fail "a refused setup left files"

    step "setup"
    # shellcheck disable=SC2016  # the $ is part of the name
    mkdir -p '/srv/odd [1]* $HOME' /data/real /home/user/.cache
    # shellcheck disable=SC2016
    echo odd > '/srv/odd [1]* $HOME/file?'
    echo linked > /data/real/file
    ln -s /data/real /srv/link
    echo cached > /home/user/.cache/file
    for i in $(seq 300); do head -c 2000 /dev/urandom > "/srv/file$i"; done
    expect 0 "$BACKUP" setup "${DEST[@]}" --recovery-saved
    if grep -qE 'a-long-password|Fatal' /tmp/out; then cat /tmp/out; fail "unexpected text in the output"; fi
    grep -q '^enable --now monknux-backup.timer monknux-backup-verify.timer$' /tmp/systemctl.log || fail "timers not enabled"
    test "$(stat -c '%a' /etc/monknux-backup /etc/monknux-backup/{password,credentials,backup.toml} | tr '\n' ' ')" = "700 600 600 600 " || fail "modes"
    test ! -e /run/monknux-backup-setup || fail "the temporary secrets were not removed"
    expect 1 "$BACKUP" setup "${DEST[@]}" --recovery-saved
    says "already exists"

    step "run"
    sed -i 's|^paths = \[|&"/srv/link", |' /etc/monknux-backup/backup.toml
    expect 0 "$BACKUP" run --dry-run
    says "Nothing was changed"
    test "$("${R[@]}" snapshots --json)" = "[]" || fail "the dry run created a snapshot"
    # Restic would prefer these over the file
    expect 0 env AWS_ACCESS_KEY_ID=wrong RESTIC_REPOSITORY=/wrong "$BACKUP" run
    says "Backup complete"
    expect 0 "$BACKUP" run
    "${R[@]}" snapshots --json | python3 -c '
import json, sys
s = json.load(sys.stdin)
assert len(s) == 2, len(s)
assert s[1]["parent"] == s[0]["id"], "the second backup read everything again"
assert s[1]["summary"]["files_unmodified"] > 300'
    "${R[@]}" ls latest > /tmp/ls
    for path in /data/real/file /etc/monknux-backup/backup.toml /var/lib/monknux/backup/packages-manual.txt; do
        grep -qx "$path" /tmp/ls || fail "$path is not in the backup"
    done
    if grep -qE '^/etc/monknux-backup/(password|credentials)|\.cache/file' /tmp/ls; then fail "excluded files are in the backup"; fi

    step "status and list, without root for the first"
    test "$(stat -c %a "$STATE")" = 644 || fail "mode of the state"
    expect 0 setpriv --reuid=65534 --regid=65534 --clear-groups "$BACKUP" status --json
    says '"health": "ok"'
    doctor schedule=ok last_run=ok restore_test=ok
    expect 1 setpriv --reuid=65534 --regid=65534 --clear-groups "$BACKUP" list
    says "must run as root"
    expect 0 "$BACKUP" list --json
    says '"source": "files"'

    step "verify"
    expect 0 "$BACKUP" verify
    says "20 random files restored"
    test ! -e /var/cache/monknux-backup/verify || fail "restored files were left behind"

    step "restore"
    expect 1 "$BACKUP" restore latest --target /srv
    says "not empty"
    expect 1 "$BACKUP" restore latest --target /restore/none --include /does/not/exist
    says "nothing was restored"
    expect 0 "$BACKUP" restore latest --target /restore/all
    diff -r /srv /restore/all/srv
    expect 0 "$BACKUP" restore latest --target /restore/some --include /etc/passwd
    test "$(find /restore/some -type f)" = /restore/some/etc/passwd || fail "--include"

    step "a missing folder makes the backup incomplete"
    mv /srv /srv.away
    expect 3 "$BACKUP" run
    says "/srv does not exist"
    expect 3 "$BACKUP" status
    doctor schedule=ok last_run=warn restore_test=ok
    cp "$STATE" /tmp/state.json
    echo damaged > "$STATE"
    doctor last_run=warn
    cp /tmp/state.json "$STATE"
    mv /srv.away /srv
    expect 0 "$BACKUP" run

    step "only one at a time"
    flock /run/monknux-backup.lock sleep 3 &
    sleep 0.5
    expect 1 "$BACKUP" run
    says "is running"
    expect 0 "$BACKUP" run --wait
    says "Waiting"

    step "retention, only for this server and only when due"
    before="$("${R[@]}" snapshots --json | python3 -c 'import json, sys; print(len(json.load(sys.stdin)))')"
    test "$before" -ge 4 || fail "$before snapshots"
    "${R[@]}" backup --quiet --host other --tag monknux-files /etc/hostname
    "${R[@]}" backup --quiet --host other --tag monknux-files /etc/hostname
    sed -i 's/"last_prune_unix": [0-9]*/"last_prune_unix": 1/' "$STATE"
    expect 0 "$BACKUP" run
    says "Deleting old backups"
    # One per day, plus the oldest one: restic keeps it until there are enough backups
    "${R[@]}" snapshots --json | python3 -c '
import collections, json, sys
c = collections.Counter(s["hostname"] for s in json.load(sys.stdin))
assert c.pop("other") == 2 and list(c.values()) == [2], c'
    expect 0 "$BACKUP" verify

}

# Files and two backups: this server and another one
first_backup() {
    step "first backup"
    for i in $(seq 100); do head -c 2000 /dev/urandom > "/srv/file$i"; done
    expect 0 "$BACKUP" setup "${DEST[@]}" --recovery-saved
    expect 0 "$BACKUP" run
    "${R[@]}" backup --quiet --host other --tag monknux-files /etc/hostname
}

test_timeout() {
    first_backup
    step "the storage goes away in the middle: the time limit ends the run"
    sed -i 's/^run_timeout_min = .*/run_timeout_min = 1/' /etc/monknux-backup/backup.toml
    kill -STOP "$S3_PID"
    expect 1 timeout 100 "$BACKUP" run
    says "time limit"
    kill -CONT "$S3_PID"
    expect 1 "$BACKUP" status
    says "Attention: the last backup failed"
    sed -i 's/^run_timeout_min = .*/run_timeout_min = 360/' /etc/monknux-backup/backup.toml
    expect 0 "$BACKUP" run
}

test_recovery() {
    first_backup
    step "a new server"
    mv /etc/monknux-backup /etc/monknux-backup.old
    rm -rf /var/lib/monknux/backup /var/cache/monknux-backup
    : > /tmp/systemctl.log
    expect 1 "$BACKUP" setup "${DEST[@]}" --recovery-saved
    says "already a repository"
    expect 1 "$BACKUP" connect "${DEST[@]/srv1/wrong}"
    says "repository not found"
    expect 1 "$BACKUP" connect "${DEST[@]}"
    says "choose a server with --host"
    expect 0 "$BACKUP" connect "${DEST[@]}" --host "$(hostname)"
    if grep -q '^enable' /tmp/systemctl.log; then fail "connect must not turn the backups on"; fi
    doctor schedule=warn last_run=ok restore_test=ok
    expect 0 "$BACKUP" restore latest --target /restore/new
    diff -r /srv /restore/new/srv

    step "a damaged repository is found"
    python3 - <<'EOF'
import boto3
s3 = boto3.client("s3", endpoint_url="http://127.0.0.1:5000", region_name="us-east-1",
                  aws_access_key_id="TESTKEYID", aws_secret_access_key="TESTSECRETKEY")
for o in s3.list_objects_v2(Bucket="bucket", Prefix="srv1/data/")["Contents"]:
    body = bytearray(s3.get_object(Bucket="bucket", Key=o["Key"])["Body"].read())
    for i in range(0, len(body), 100):
        body[i] ^= 255
    s3.put_object(Bucket="bucket", Key=o["Key"], Body=bytes(body))
EOF
    rm -rf /var/cache/monknux-backup
    expect 1 "$BACKUP" verify
    says "FAILED: files"
    expect 1 "$BACKUP" status
    says "restore test failed"
    doctor schedule=warn last_run=ok restore_test=fail

    step "remove and purge"
    dpkg -r monknux-backup > /dev/null
    test ! -e "$BACKUP" && test ! -e "$DOCTOR" || fail "the program was not removed"
    dpkg -P monknux-backup > /tmp/out 2>&1
    says "was kept"
    test -e /etc/monknux-backup/password || fail "purge deleted the password"
    test ! -e "$STATE" || fail "purge kept the state"
}

test_databases() {
    step "start the databases"
    pg_ctlcluster "$(ls /etc/postgresql)" main start
    install -d -o mysql -g mysql /run/mysqld
    mariadbd-safe > /dev/null 2>&1 &
    for _ in $(seq 100); do mariadb -e 'SELECT 1' > /dev/null 2>&1 && break; sleep 0.2; done
    runuser -u postgres -- psql -qc 'CREATE TABLE t (v text)' -c "INSERT INTO t VALUES ('from-postgresql')"
    mariadb -e "CREATE DATABASE d; CREATE TABLE d.t (v text); INSERT INTO d.t VALUES ('from-mariadb')"
    printf 'postgresql.service\nmariadb.service\n' > /tmp/active

    step "setup finds them, and the dumps are complete"
    expect 0 "$BACKUP" setup "${DEST[@]}" --recovery-saved
    says "Database dump: postgresql (pg_dumpall)"
    says "Database dump: mariadb (mariadb-dump"
    expect 0 "$BACKUP" run
    expect 0 "$BACKUP" verify
    says "OK: dump postgresql"
    says "OK: dump mariadb"

    step "restore into empty databases"
    expect 0 "$BACKUP" restore latest --source postgresql --target /restore/pg
    expect 0 "$BACKUP" restore latest --source mariadb --target /restore/my
    runuser -u postgres -- psql -qc 'DROP TABLE t'
    mariadb -e 'DROP DATABASE d'
    runuser -u postgres -- psql -q < /restore/pg/postgresql.sql > /dev/null 2>&1
    mariadb < /restore/my/mariadb.sql
    test "$(runuser -u postgres -- psql -Atc 'SELECT v FROM t')" = from-postgresql || fail "PostgreSQL"
    test "$(mariadb -Ne 'SELECT v FROM d.t')" = from-mariadb || fail "MariaDB"

    step "a failed dump fails the run, and keeps the other backups"
    count() { "${R[@]}" snapshots --json --tag "$1" | python3 -c 'import json, sys; print(len(json.load(sys.stdin)))'; }
    pg_ctlcluster "$(ls /etc/postgresql)" main stop
    expect 1 "$BACKUP" run
    says "dump postgresql"
    test "$(count monknux-db-postgresql) $(count monknux-db-mariadb) $(count monknux-files)" = "1 2 2" || fail "snapshots"
    expect 1 "$BACKUP" status

    step "a running database without a dump is reported"
    python3 - <<'EOF'
import re
path = "/etc/monknux-backup/backup.toml"
text = open(path).read()
open(path, "w").write(re.sub(r"\[\[dump\]\]\nname = \"postgresql\".*?(?=\[\[dump\]\])", "", text, flags=re.S))
EOF
    expect 0 "$BACKUP" run
    says "postgresql is running but has no dump"

    step "a dump that ends early is found"
    python3 - <<'EOF'
import re
path = "/etc/monknux-backup/backup.toml"
text = open(path).read()
open(path, "w").write(re.sub(r"command = \[.*?\]", 'command = ["echo", "cut"]', text, flags=re.S))
EOF
    expect 0 "$BACKUP" run
    expect 1 "$BACKUP" verify
    says "does not have the text that marks its end"
}

# HTTPS, and a key that only reaches one bucket. Needs S3_SERVER=minio.
test_access() {
    local url=https://127.0.0.1:5443
    # The key of srv1 may only delete the objects that match $1
    policy() {
        python3 - "$@" > /tmp/policy.json <<'EOF'
import json, sys
def allow(actions, resource):
    return {"Effect": "Allow", "Action": actions, "Resource": ["arn:aws:s3:::" + resource]}
statements = [allow(["s3:ListBucket", "s3:GetBucketLocation"], "backup-srv1"),
              allow(["s3:GetObject", "s3:PutObject"], "backup-srv1/*"),
              allow(["s3:DeleteObject"], "backup-srv1/" + sys.argv[1])]
print(json.dumps({"Version": "2012-10-17", "Statement": statements}))
EOF
        mc -q admin policy create local srv1 /tmp/policy.json > /dev/null
    }
    setup() {
        "$BACKUP" setup --provider custom --endpoint "$url" --bucket "$1" --prefix srv1 \
            --credentials-file "$2" --password-file /root/password --recovery-saved
    }
    nothing_left() { test ! -e /etc/monknux-backup || fail "a refused setup left files"; }

    step "start MinIO with HTTPS"
    mkdir /tmp/certs
    openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes -days 2 -subj /CN=test \
        -addext subjectAltName=IP:127.0.0.1 -keyout /tmp/certs/private.key -out /tmp/certs/public.crt 2> /dev/null
    MINIO_ROOT_USER=admin MINIO_ROOT_PASSWORD=admin-password \
        minio server --quiet --certs-dir /tmp/certs --address 127.0.0.1:5443 /tmp/minio-https > /tmp/https.log 2>&1 &
    HTTPS_PID=$!
    export MC_INSECURE=1
    for _ in $(seq 50); do mc -q alias set local "$url" admin admin-password > /dev/null 2>&1 && break; sleep 0.2; done
    mc -q mb local/backup-srv1 local/backup-srv2 > /dev/null
    policy '*'
    mc -q admin user add local KEYSRV1 secret-of-srv1 > /dev/null
    mc -q admin policy attach local srv1 --user KEYSRV1 > /dev/null
    printf '[default]\naws_access_key_id = KEYSRV1\naws_secret_access_key = secret-of-srv1\n' > /root/key1
    sed s/secret-of-srv1/wrong-secret/ /root/key1 > /root/key-wrong
    head -c 40000000 /dev/urandom > /srv/big
    echo small > /srv/small

    step "refuses an unknown certificate, a wrong key, and the wrong buckets"
    expect 1 setup backup-srv1 /root/key1
    says "certificate"
    nothing_left
    cp /tmp/certs/public.crt /usr/local/share/ca-certificates/test.crt
    update-ca-certificates > /dev/null 2>&1
    expect 1 setup backup-srv1 /root/key-wrong
    nothing_left
    expect 1 setup backup-srv2 /root/key1
    nothing_left
    printf '[default]\naws_access_key_id = admin\naws_secret_access_key = admin-password\n' > /root/key-admin
    expect 1 setup backup-srv3 /root/key-admin
    says "bucket does not exist"
    if grep -q "retrying" /tmp/out; then fail "the retries of restic are shown"; fi
    nothing_left
    test -z "$(mc -q ls --recursive local/backup-srv1 local/backup-srv2)" || fail "a refused setup created objects"

    step "works with a key for one bucket"
    expect 0 setup backup-srv1 /root/key1
    expect 0 "$BACKUP" run
    expect 0 "$BACKUP" verify
    expect 0 "$BACKUP" restore latest --target /restore/all
    diff -r /srv /restore/all/srv
    sed -i 's/"last_prune_unix": [0-9]*/"last_prune_unix": 1/' "$STATE"
    expect 0 "$BACKUP" run
    says "Deleting old backups"
    expect 0 "$BACKUP" verify

    step "a backup only deletes its own locks"
    policy 'srv1/locks/*'
    expect 0 "$BACKUP" run

    step "a revoked key fails the run"
    mc -q admin user disable local KEYSRV1 > /dev/null
    sed -i 's/^run_timeout_min = .*/run_timeout_min = 1/' /etc/monknux-backup/backup.toml
    expect 1 "$BACKUP" run
    expect 1 "$BACKUP" status
}

case "$PART" in
    access) test_access ;;
    files) test_files ;;
    timeout) test_timeout ;;
    recovery) test_recovery ;;
    databases) test_databases ;;
    *) fail "unknown part $PART" ;;
esac
echo "OK: $PART"
