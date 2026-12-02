+++
title = "Getting started"
weight = 1
[extra]
nav = "getting started"
+++

## Attaching a folder

Click **Open Folder…** and pick the folder you want to keep safe, or an empty one to start from, then **Start a new
folder**. The app creates a hidden `.mbr` folder inside it, where it keeps everything it needs, and reopens the same
folder the next time it starts.

To bring back a folder you lost instead, pick **Restore a lost folder**: see [restoring](../metadata/#restoring-a-lost-folder).

Before adding a [remote](../remotes/), set the folder's master password in **Settings → Metadata**. Every remote is
encrypted with it, and it cannot be changed afterwards: see [the master password](../settings/#the-master-password).

## Adding files

Put files into the folder however you like: copy them in, save them from another program, move whole folders of
photos. Then click **Rescan**. Every new file is stored in `.mbr/blobs/`, named after its content, and replaced by a
link to it, so it still opens like a normal file.

**Add files…** (**+** on a phone) picks files to copy into the folder and scans it for you. On Android you can also
share files with My Beloved Rubble from any other app: they land in the open folder. A file that is already there
under the same name, with the same content, is skipped rather than added twice; one with the same name but other
content is added as `name (2)`.

From then on the app knows each file's size, when it was added and where copies of it are kept. Renaming, moving and
deleting files works as usual; the next scan records what changed.

## What changes in your folder

Files you add become read-only. A program that tries to change a file in place gets an error, so a stored file can
never silently change under you. Saving a new file over the old name still works: the app records it as a new version
and keeps the previous one, which you can find in the file's details.

Nothing leaves your computer until you add a [remote](../remotes/) and upload to it.
