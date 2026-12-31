# Changelog

## [Unreleased]

## [0.1.1] - 2026-12-31

- From Monknux OS `0.5.0`, `monknuxctl doctor` shows whether the daily backups are on, and the last backup and restore test. Nothing is shown before the setup.

## [0.1.0] - 2026-12-31

First version (beta). It is tested with MinIO and a simulated S3 service, and **not yet against real R2 or S3 buckets**. Keep another backup of anything important.

- `setup` creates an encrypted restic repository on Cloudflare R2, Amazon S3, or compatible storage, shows a recovery kit once, and turns on daily backups.
- `run` backs up folders, the package list, and PostgreSQL and MariaDB dumps, which never touch the disk. Old backups are deleted once a week.
- `verify` tests every month that the backups can be restored: the repository, random files, and the latest dump of each database.
- `restore` writes to an empty folder only, and `connect` uses the backups of another server.
- `status`, without root or network access, and `--json` for `status` and `list`.
