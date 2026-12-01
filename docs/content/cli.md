+++
title = "Command line"
weight = 7
[extra]
nav = "command line"
+++

Everything the app does is also available from the `mbr` command. Every command except `init` and `restore` works
from anywhere inside an attached folder. Files can be named by path, by full hash, or by the first few characters of their hash (at
least 6).

```
mbr init [dir]                    attach mbr to a folder
mbr restore [dir] (--from <type> | --backup FILE)
                                  make a folder the one a metadata backup
                                  describes: from a remote (asking for the
                                  password and its settings) or a backup file
mbr scan                          take in new files, record removals
mbr ls                            list tracked files
mbr info <path|hash>              full details of one file
mbr remote types                  list the kinds of storage mbr can set up
mbr remote setup <name> <type> [--unencrypted] [--set KEY=VALUE...]
                                  set up a new remote, asking for each field
                                  not given with --set (any rclone option)
mbr remote ls                     list remotes
mbr remote show <name>            a remote's settings (secrets hidden)
mbr remote edit <name> [--rename NEW] [--set KEY=VALUE...]
                                  rename or change settings
mbr remote scan [name...]         list remotes fully, record what they hold
mbr remote rm <name>              forget a remote
mbr push <remote> [path|hash...]  upload (default: everything not there yet)
mbr pull <remote> [path|hash...]  download from one remote (default: all it
                                  holds that is missing here)
mbr fetch <path|hash>...          download from any remote that has them
mbr check <remote> [path|hash...] ask a remote about specific files
mbr fsck [--remote R] [path|hash...]
                                  check files for damage
mbr drop (--all | path|hash...)   free up space: remove local copies that
                                  enough remotes hold
mbr drop --from <remote> [--yes] <path|hash>...
                                  delete the copies on a remote
mbr erase [--yes] <path|hash>...  erase files and forget them (once no
                                  remote holds them)
mbr tag add|rm <tag> <path|hash>...
                                  tag or untag files
mbr tag ls [path|hash]            tags in use (with counts), or a file's
mbr date set <date> [--uncertainty SECONDS] <path|hash>...
                                  the date the content is from (UTC):
                                  2019, 2019-05, 2019-05-03 14:30, @unix…
mbr date clear <path|hash>...     clear it
mbr field set <NAME=VALUE> <path|hash>...
                                  set a structured field
mbr field rm <name> <path|hash>...
                                  clear a field
mbr field ls [path|hash]          field names in use, or a file's fields
mbr gc [--purge [--older-than DAYS] [--yes]]
                                  free up (or delete everywhere) old versions
                                  and deleted files
mbr config min-copies [N]         show or set how many copies to keep
mbr config password               set the master password (before any
                                  remote), or type it on this device
mbr peer id                       this device's id, to add it elsewhere
mbr peer add <id> [--name NAME]   sync with a device (which adds this one too)
mbr peer rm <id|name>             stop syncing with a device
mbr peer ls                       list the peers, and devices announced in the folder but not added
mbr sync [--watch]                scan, then sync with every peer; --watch
                                  keeps syncing every minute
mbr metadata status               where metadata is backed up, and when
mbr metadata add|rm <remote>...   choose the remotes for metadata backups
mbr metadata backup               encrypt and upload the metadata
```

`mbr gc --purge` deletes old versions and deleted files everywhere, remotes included, after asking you to confirm.
`mbr drop --from` and `mbr erase` ask too (type `delete` or `erase`), unless given `--yes`.

Tags, dates and fields belong to a file's content: every name of the same blob shares them, and a new version of a
file starts without any. See [Tags, dates and fields](../files/#tags-dates-and-fields).
