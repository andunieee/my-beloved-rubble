+++
title = "Files"
weight = 2
[extra]
nav = "files"
+++

The **Blobs** tab lists every file in the folder. A green dot means the file's content is on this computer; an empty
dot means it is stored only elsewhere and has to be downloaded before it can be opened. Next to it are the remotes
holding a copy, shown in red when there are fewer copies than the [minimum](../remotes/#how-many-copies).

## Selecting files

- **Click** a file to select it and see its details: hash, size, when it was added, where it is stored, other names it
  goes by and its previous versions.
- **Ctrl+click** (**⌘+click** on a Mac) adds a file to the selection, or removes it.
- **Shift+click** selects every file between the last one clicked and this one.
- **Drag** across rows to select them.
- **Ctrl+A** selects everything; **Esc** clears the selection.

## Working with selected files

The sidebar has two sections for the selected files.

### On a remote

Pick a remote, then:

- **Upload** sends the selected files that are on this computer to the remote.
- **Download** fetches the selected files that are missing here, trying the chosen remote first and then any other
  remote that has them.
- **Check** asks the remote whether it has each file, of the right size, and corrects the records if not. It is quick:
  nothing is downloaded.
- **Verify on remote** downloads the remote's copies and checks their content against their hash, which **Check**
  can't: it catches a copy that is there but damaged. A damaged copy is deleted from the remote, so uploading again
  replaces it. It takes as long as downloading the files.
- **Delete from remote** deletes the remote's copies, after asking. If that leaves a file stored nowhere else, the
  question says so.

### In this folder

- **Tags**, **Date** and **Fields** open an editor for the selected files' [tags, date and
  fields](#tags-dates-and-fields).
- **Rename or move** (with one file selected) gives it a new name. Write a path, such as `photos/2019/beach.jpg`, to
  move it into a folder, which is made if it doesn't exist. Its old name is kept as one it "was".
- **Shrink** makes the selected images and videos smaller, as a new version of each file: images are scaled down to
  2560 pixels on their longest side (JPEGs are also compressed again, at quality 85), videos to 1920 pixels, encoded
  again as H.264 (VP9 for WebM). Every name of the file gets the new version, along with its tags, date and fields;
  the original stays as its [previous version](#keeping-files-safe), until it is cleaned up. A file that would not get
  smaller is left as it is. Images are shrunk on every device; videos only on a computer with
  [ffmpeg](https://ffmpeg.org) installed. Only JPEG, PNG and WebP images, and MP4, MOV, MKV, WebM, AVI and 3GP videos,
  can be shrunk.
- **Free up space** removes this computer's copy of the selected files, to make room. It only does so for files that
  enough remotes (the [minimum](../remotes/#how-many-copies)) are confirmed to hold right now: each remote is asked
  directly, not just the records. The files stay listed and can be downloaded again.
- **Verify** reads this computer's copies again and checks they still match what was stored. A damaged copy is set
  aside in `.mbr/corrupt/`, so it can be downloaded again from a remote.
- **Remove this name** (or **these names**) removes the selected files from the folder, as deleting them would, but
  not their content: a file that goes by other names too stays under those (see [Duplicates](#duplicates)). Content
  left with no name at all stays as an old version, until it is cleaned up. Devices syncing the folder remove the
  names too. It asks first.
- **Erase and forget** removes the selected files from the folder for good: this computer's copy, every name they go
  by, their past names, their tags, dates and fields. Devices syncing the folder erase them too. It is refused while
  any remote holds them: delete them there first, so nothing is left on a remote that the folder no longer knows
  about. It asks before erasing, and can't be undone.

## Duplicates

The same content can go by several names: a photo copied into two folders is stored once, and each copy is a name of
it. A file's details list its other names under "also as". When some file has another name, **Duplicates** at the
top of the list shows only those files, each content's names together, every other one shaded. Select the names you
don't want and **Remove these names**: the content stays under the names left.

## Tags, dates and fields

Files can be described in three ways, shown at the top of their details:

- **Tags**: free text, as many as you like. The editor lists the tags used on other files, to pick from, and takes new
  ones.
- **Date**: when the content is from (a photo's day, a letter's date), as opposed to when it was added to the folder.
  Write it as `2019-05-03 14:30`, `2019-05-03`, `2019-05` or `2019`, in UTC, or pick a day on the calendar. A month or a
  year alone means the whole of it: mbr keeps the middle of that span and how far either way it reaches.
- **Fields**: `name: value` pairs, such as `camera: X100V` or `place: Lisbon`. The editor lists the names used on other
  files, to pick from; pick one or type a new name, then its value. Click a field to change its value.

With several files selected, editing applies to all of them; a field or date that differs between them shows as
"(varies)".

They describe a file's *content*: every name of the same blob shares them, and a new version of a file (new content
under the same name) starts without any. They are part of the folder's metadata, so they sync with your other devices
and are in the metadata backups. From the command line: `mbr tag`, `mbr date` and `mbr field` (see [Command
line](../cli/)).

## Keeping files safe

With nothing selected, the sidebar shows whether every file has enough copies, and offers two actions on the whole
folder:

- **Verify all local copies** checks every file stored on this computer for damage, as **Verify** does above. Disks
  do fail slowly; it is worth doing now and then.
- **Clean up old versions** frees the space taken by previous versions of files and by deleted files, under the same
  rule as **Free up space**: only what enough remotes hold is removed from here. To delete old versions everywhere,
  remotes included, use [`mbr gc --purge`](../cli/).

## Activity

Uploads, downloads, scans of remotes, checks, verifications, freeing space and metadata backups don't have to wait
for each other: start as many as you like. They queue up and run one at a time, in the order they were started. The
activity icon (two arrows) at the top shows how many are running or waiting, and opens the list of them: the one
running, how far it got, and the ones waiting their turn.

**Cancel** takes a waiting action off the queue, or stops the running one after the file it is on. Closing or
switching folders cancels the folder's actions.

Below the queue are the last 100 finished actions, from every folder, and how each went. They are kept on this device
only, and **Clear the list** forgets them.
