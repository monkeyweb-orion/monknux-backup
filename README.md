# monknux-backup

Encrypted off-server backups for [Monknux OS](https://monknux.monkey.eng.br): folders and databases, every day, to Cloudflare R2, Amazon S3, or compatible storage, with a restore test every month. [restic](https://restic.net) does the work; this package sets it up, schedules it, and checks it.

> **Status:** `0.1` is a beta. It is tested with MinIO and a simulated S3 service, and **not yet against real R2 or S3 buckets**. Keep another backup of anything important.

## Install

```bash
sudo apt update
sudo apt install monknux-backup
```

Installing it does not turn anything on.

## Set up

Create one bucket and one access key **for each server**, so that a compromised server cannot reach the backups of the others. The key needs to read, write, list, and delete objects in that bucket only.

```bash
alias monknux-backup='sudo /usr/libexec/monknux/monknux-backup'

monknux-backup setup --provider r2 --account-id ACCOUNT_ID --bucket BUCKET      # add --jurisdiction eu if the bucket has one
monknux-backup setup --provider s3 --region REGION --bucket BUCKET
monknux-backup setup --provider custom --endpoint https://s3.example.com --bucket BUCKET
```

It asks for the access key and shows a **recovery kit**, once. Save it outside the server: **without the password in it, nobody can open the backups**.

For automation, use `--credentials-file` (in the format of the AWS credentials file), `--password-file`, and `--recovery-saved`.

`monknuxctl backup` will run the same program once Monknux OS `0.5.0` is out. From that version, `monknuxctl doctor` also shows the checks `backup.schedule`, `backup.last_run`, and `backup.restore_test`, without `sudo` and without network.

## Use

| Command | Effect |
|---|---|
| `status [--json]` | Shows the last results. Works without `sudo` and without network |
| `run [--dry-run]` | Backs up now |
| `list [--json]` | Lists the backups |
| `verify` | Tests that the backups can be restored |
| `restore latest --target DIR` | Restores the folders into an empty folder. `--include PATH` restores only a part |
| `restore latest --source postgresql --target DIR` | Restores a database dump as a `.sql` file |
| `connect ...` | Uses the backups of another server. Same options as `setup` |
| `enable`, `disable` | Turns the daily backup and the monthly test on or off. Never deletes backups |

| Exit status | Meaning |
|---|---|
| `0` | Success |
| `1` | Error, or for `status`, a failure |
| `2` | Wrong usage, or not configured |
| `3` | The backup is incomplete, or for `status`, something needs attention |

## What is backed up

- `/etc`, `/home`, `/root`, `/srv`, `/opt`, `/usr/local`, and `/var/www`, if they exist during the setup.
- The list of installed packages.
- PostgreSQL and MariaDB, if they are running during the setup, as dumps that never touch the disk.

**Not included unless you add them:** container volumes, databases in containers, and any other folder. `setup` warns about the containers it finds.

Change it in `/etc/monknux-backup/backup.toml`:

```toml
[files]
paths = ["/etc", "/home", "/var/lib/docker/volumes/site/_data"]
exclude = ["/home/*/.cache"]

[[dump]]
name = "app"
user = "root"
command = ["docker", "exec", "app-db", "pg_dumpall", "-U", "postgres"]
end_marker = "PostgreSQL database cluster dump complete"   # optional: `verify` looks for it

[retention]
daily = 7
weekly = 4
monthly = 6

[limits]
upload_kib = 0          # KiB per second; 0 means no limit
run_timeout_min = 360
```

Old backups are deleted once a week, and only if no backup failed. If you remove a dump from the file, its old backups stay.

## Restore on a new server

1. Create a new access key, and run the `connect` command of the recovery kit.
2. `monknux-backup restore latest --target /var/restore`, then copy what you need.
3. Restore the databases with `--source`, and load each `.sql` file with `psql` (as `postgres`) or `mariadb`.
4. When this server replaces the old one, run `monknux-backup enable`.

The recovery kit also has the commands for any other Linux, using only restic. Rehearse a full restore every six months: `verify` proves that the data comes back, not that your application starts with it.

## Limits

- Someone who controls the server as root can also **delete its backups**. A protected mode is planned.
- A database that stores its files in one of the folders, such as SQLite, is copied while in use. Add a `[[dump]]` for it.
- Restoring over the running system is not supported.
- Network folders mounted inside the listed ones are included. Exclude them if you do not want that.

## Development

```bash
cargo test
packaging/build-deb.sh amd64        # or arm64; the package goes to dist/
# Each part in a disposable container: files, timeout, recovery, and databases
docker run --rm --init -v "$PWD:/src:ro" debian:trixie-slim \
  /src/tests/test-backup.sh /src/dist/monknux-backup_0.1.0_amd64.deb files
# The same parts and `access` with MinIO: HTTPS, wrong keys, and a key for a single bucket
docker build -t backup-minio tests/minio
docker run --rm --init --network none -e S3_SERVER=minio -v "$PWD:/src:ro" backup-minio \
  /src/tests/test-backup.sh /src/dist/monknux-backup_0.1.0_amd64.deb access
tests/test-image.sh IMAGE.qcow2 dist/monknux-backup_0.1.0_amd64.deb S3_PORT   # needs QEMU and a simulated S3 service
```

## License

[MIT](LICENSE). See [THIRD-PARTY-LICENSES.md](THIRD-PARTY-LICENSES.md).
