#!/usr/bin/env bash
# Test the package in a Monknux OS image, with systemd: tests/test-image.sh IMAGE.qcow2 PACKAGE.deb S3_PORT
# S3_PORT is a simulated S3 service on 127.0.0.1 of this computer, such as moto_server.
# The image is not changed: the virtual machine (amd64) runs on a temporary copy-on-write disk.
# FOLDERS is the number of folders with 1,000 files each: 50 by default.
# MONKNUXCTL is a static monknuxctl 0.5.0 or later, to test `monknuxctl doctor` in an older image.
# NO_KVM=1 emulates the processor, with fewer files: slower, but works while another program uses KVM.
set -euo pipefail

USAGE="usage: tests/test-image.sh IMAGE.qcow2 PACKAGE.deb S3_PORT"
IMAGE="$(realpath "${1:?$USAGE}")"
DEB="$(realpath "${2:?$USAGE}")"
S3_PORT="${3:?$USAGE}"
NAME="$(basename "$IMAGE" .qcow2)"
TMP="$(mktemp -d)"
QEMU_PID=""

cleanup() {
    if [ -n "$QEMU_PID" ]; then
        kill "$QEMU_PID" 2>/dev/null || true
        wait "$QEMU_PID" 2>/dev/null || true
    fi
    rm -rf "$TMP"
}
trap cleanup EXIT
if [ -n "${NO_KVM:-}" ]; then
    CPU=(-accel tcg -cpu max -smp 2)
    FOLDERS="${FOLDERS:-2}" BOOT_WAIT=300
else
    CPU=(-enable-kvm -cpu host -smp 2)
    FOLDERS="${FOLDERS:-50}" BOOT_WAIT=60
fi
fail() { echo "ERROR: ${NAME}: $*" >&2; exit 1; }
step() { echo "== [${SECONDS}s] $*"; }

ssh-keygen -q -t ed25519 -N "" -C backup-test -f "$TMP/key"
mkdir "$TMP/seed"
printf 'instance-id: backup-test\nlocal-hostname: backup-test\n' > "$TMP/seed/meta-data"
cat > "$TMP/seed/user-data" <<EOF
#cloud-config
users:
  - name: monknux
    sudo: ALL=(ALL) NOPASSWD:ALL
    groups: [adm, sudo]
    shell: /bin/bash
    ssh_authorized_keys: ["$(cat "$TMP/key.pub")"]
EOF
xorriso -as mkisofs -quiet -output "$TMP/seed.iso" -volid cidata -joliet -rock "$TMP/seed" 2>/dev/null
qemu-img create -q -f qcow2 -F qcow2 -b "$IMAGE" "$TMP/disk.qcow2"
cp /usr/share/OVMF/OVMF_VARS_4M.ms.fd "$TMP/vars.fd"
PORT="$(python3 -c 'import socket; s = socket.socket(); s.bind(("127.0.0.1", 0)); print(s.getsockname()[1])')"

qemu-system-x86_64 "${CPU[@]}" -machine q35,smm=on -m 1024 -display none -monitor none \
    -global driver=cfi.pflash01,property=secure,value=on \
    -drive if=pflash,format=raw,readonly=on,file=/usr/share/OVMF/OVMF_CODE_4M.ms.fd \
    -drive "if=pflash,format=raw,file=$TMP/vars.fd" \
    -drive "file=$TMP/disk.qcow2,if=virtio,format=qcow2" \
    -drive "file=$TMP/seed.iso,media=cdrom,readonly=on" \
    -netdev "user,id=net0,hostfwd=tcp:127.0.0.1:${PORT}-:22" -device virtio-net-pci,netdev=net0 \
    -serial "file:$TMP/serial.log" &
QEMU_PID=$!

OPTIONS=(-i "$TMP/key" -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o LogLevel=ERROR
    -o ConnectTimeout=3 -o BatchMode=yes)
guest() { ssh "${OPTIONS[@]}" -p "$PORT" monknux@127.0.0.1 "$@"; }

step "boot"
for _ in $(seq "$BOOT_WAIT"); do
    kill -0 "$QEMU_PID" 2>/dev/null || fail "the virtual machine stopped"
    if guest true 2>/dev/null; then READY=1; break; fi
    sleep 1
done
[ -n "${READY:-}" ] || { tail -n 20 "$TMP/serial.log" >&2; fail "no SSH access after the wait"; }
step "wait for cloud-init"
guest 'sudo cloud-init status --wait >/dev/null' || true

scp -q "${OPTIONS[@]}" -P "$PORT" "$DEB" monknux@127.0.0.1:/tmp/package.deb
if [ -n "${MONKNUXCTL:-}" ]; then scp -q "${OPTIONS[@]}" -P "$PORT" "$MONKNUXCTL" monknux@127.0.0.1:/tmp/monknuxctl; fi
cat > "$TMP/terminal.py" <<'EOF'
# Answer the questions of `setup` on a real terminal
import os, pty, re, sys, termios, time
answers = [(b"Access key ID", b"TESTKEYID"), (b"Secret access key", b"TESTSECRETKEY"), (b"last 6 characters", None)]
pid, fd = pty.fork()
if pid == 0:
    os.execvp(sys.argv[1], sys.argv[1:])
seen = everything = b""
while True:
    try:
        data = os.read(fd, 4096)
    except OSError:
        break
    if not data:
        break
    seen += data
    everything += data
    if answers and answers[0][0] in seen:
        _, answer = answers.pop(0)
        if answer is None:
            answer = re.search(rb"Password:\s+([0-9a-f]{64})", everything).group(1)[-6:]
        else:
            # The question appears a moment before the terminal stops showing what is typed
            limit = time.monotonic() + 10
            while termios.tcgetattr(fd)[3] & termios.ECHO:
                assert time.monotonic() < limit, "the terminal would show the key"
                time.sleep(0.01)
        seen = b""
        os.write(fd, answer + b"\n")
code = os.waitstatus_to_exitcode(os.waitpid(pid, 0)[1])
assert b"TESTSECRETKEY" not in everything, "the secret key was shown"
print(re.sub(rb"[0-9a-f]{64}", b"<password>", everything).decode())
sys.exit(code)
EOF
scp -q "${OPTIONS[@]}" -P "$PORT" "$TMP/terminal.py" monknux@127.0.0.1:/tmp/terminal.py
step "test in the guest"
guest "sudo S3_PORT=$S3_PORT FOLDERS=$FOLDERS bash -s" <<'EOF' || fail "the test in the guest failed"
set -euo pipefail
fail() { echo "ERROR: $*" >&2; journalctl -u 'monknux-backup*' -o cat --no-pager | tail -n 20; exit 1; }
step() { echo "== [guest ${SECONDS}s] $*"; }
BACKUP=/usr/libexec/monknux/monknux-backup
UNITS=(monknux-backup.timer monknux-backup-verify.timer)
DOCTOR=/usr/libexec/monknux/doctor.d/backup
# "ID=status" of each backup check, without root: from the program, and from `monknuxctl doctor` if there is one to test
doctor() {
    local got
    got="$(runuser -u monknux -- env -i PATH=/usr/bin:/bin "$DOCTOR" | python3 -c 'import json, sys
print(*(c["id"] + "=" + c["status"] for c in json.load(sys.stdin)["checks"]))')"
    [ "$got" = "$*" ] || fail "doctor checks: \"$got\" instead of \"$*\""
    [ -e /tmp/monknuxctl ] || return 0
    # It ends with status 1 if any other check of the image fails
    runuser -u monknux -- /tmp/monknuxctl doctor --json > /tmp/doctor.json || true
    got="$(python3 -c 'import json
checks = json.load(open("/tmp/doctor.json"))["checks"]
print(*(c["id"].removeprefix("backup.") + "=" + c["status"] for c in checks if c["category"] == "backup"))')"
    [ "$got" = "$*" ] || fail "monknuxctl doctor: \"$got\" instead of \"$*\""
    echo "monknuxctl doctor: ${got:-no backup checks}"
}
step "install"
apt-get update -qq
apt-get install -y -qq --no-install-recommends /tmp/package.deb > /tmp/apt.log 2>&1 || { cat /tmp/apt.log; fail "install"; }
systemd-analyze verify "${UNITS[@]}" "${UNITS[@]/.timer/.service}"
for unit in "${UNITS[@]}"; do
    if systemctl is-enabled -q "$unit" || systemctl is-active -q "$unit"; then fail "$unit is on before the setup"; fi
done
doctor

step "create the files"
# With KVM: 50,000 files and 900 MB
python3 - <<'PY'
import os
for d in range(int(os.environ["FOLDERS"])):
    os.makedirs(f"/srv/tree/{d}")
    for f in range(1000):
        with open(f"/srv/tree/{d}/{f}", "wb") as out:
            out.write(os.urandom(18000))
PY
step "setup"
python3 /tmp/terminal.py "$BACKUP" setup --provider custom --endpoint "http://10.0.2.2:$S3_PORT" --bucket vm-test --prefix "$(cat /proc/sys/kernel/random/uuid)" > /tmp/setup.log || { cat /tmp/setup.log; fail "setup"; }
grep -q "Backups are on" /tmp/setup.log || fail "setup did not finish"
for unit in "${UNITS[@]}"; do systemctl is-active -q "$unit" || fail "$unit is off after the setup"; done
systemctl list-timers --no-pager "${UNITS[@]}" | cat

step "backups and verification"
for unit in monknux-backup monknux-backup monknux-backup-verify; do
    start=$SECONDS
    systemctl start "$unit.service" || fail "$unit"
    journalctl -u "$unit" -o cat --no-pager | grep -E 'Consumed|complete' | tail -n 2
    echo "$unit: $((SECONDS - start)) s"
done
"$BACKUP" status || fail "status"
step "doctor"
doctor schedule=ok last_run=ok restore_test=ok
"$BACKUP" disable > /dev/null
doctor schedule=warn last_run=ok restore_test=ok
"$BACKUP" enable > /dev/null
doctor schedule=ok last_run=ok restore_test=ok
if journalctl -b -o cat --no-pager | grep -q TESTSECRETKEY; then fail "the secret key is in the journal"; fi
monknuxctl config export /tmp/config.tar.gz > /dev/null
if tar -tzf /tmp/config.tar.gz | grep -q monknux-backup; then fail "config export has the secrets"; fi
step "purge"
apt-get purge -y -qq monknux-backup > /tmp/purge.log 2>&1
test ! -e "$DOCTOR" || fail "the doctor checks were not removed"
grep -q "was kept" /tmp/purge.log || fail "purge message"
test -z "$(systemctl list-timers --no-legend 'monknux-backup*')" || fail "timers left after purge"
EOF
echo "OK: $NAME"
