# Bulk upload, step by step

This guide uploads a folder of files to the Internet Archive as one or more items, using a spreadsheet to say which file goes in which item and what each item is called. It assumes you have never used a command-line tool before.

You type each command into a terminal window (Terminal on macOS, PowerShell on Windows) and press Return. The examples assume your files are in a folder called `my-scans` inside your `Documents` folder.

## 1. Install

On macOS or Linux, paste this into Terminal and press Return:

```sh
curl -fsSL https://raw.githubusercontent.com/internetarchivecanada/ia/main/install.sh | sh
```

Then close the window and open a new one.

On Windows, download `ia-x86_64-pc-windows-msvc.exe` from the [latest release](https://github.com/internetarchivecanada/ia/releases/latest), rename it to `ia-cli.exe` (if File Explorer does not show the `.exe` ending, type only `ia-cli`), and move it into `Documents`, next to `my-scans`. Open PowerShell and go to that folder (this command finds `Documents` even when OneDrive keeps it):

```sh
cd ([Environment]::GetFolderPath('MyDocuments'))
```

On Windows, type `.\ia-cli.exe` wherever this guide says `ia-cli`, always from this folder.

Check that it works:

```sh
ia-cli --version
```

It prints the version, for example `ia-cli 0.34.0`.

## 2. Log in

```sh
ia-cli config login
```

It asks for the email address and password of your archive.org account (nothing appears on screen while you type the password; that is normal), then prints `✓ Config saved to` and the file it saved your keys in. You do this once per computer.

## 3. Make a spreadsheet from your folder

Go to the folder that contains `my-scans`. On macOS or Linux:

```sh
cd ~/Documents
```

On Windows you are already there. Then make the spreadsheet:

```sh
ia-cli upload template my-scans -o batch.csv
```

It prints how many rows it wrote, for example `✓ Wrote 3 rows to batch.csv`: one row per file, found in `my-scans` and every folder inside it. Hidden files (names starting with `.`) are left out.

Run every later command from this same folder (`Documents` here): the spreadsheet names each file by its path from here, such as `my-scans/letter-1.pdf` (on Windows, `my-scans\letter-1.pdf`).

## 4. Fill in the spreadsheet

Open `batch.csv` in Excel, Numbers, LibreOffice or Google Sheets. It has these columns, with only `file` filled in:

| Column | What to put there |
|---|---|
| `identifier` | The item's unique name on archive.org, which becomes its address: `https://archive.org/details/<identifier>`. 3 to 100 characters: letters, numbers, `-`, `_` and `.` only, starting with a letter or number. It must not already be in use on archive.org; the dry run does not check this. **Rows with the same identifier are uploaded together as one item.** A row with this cell empty is skipped. |
| `file` | The file to upload. Already filled in; leave it as it is. |
| `REMOTE_NAME` | Optional. The file's name in the item, if it should differ from its name on your computer. Leave empty to keep the name (without the folder). Two files of one item with the same name in different folders need different `REMOTE_NAME`s, or the second replaces the first. |
| `mediatype` | The kind of item: `texts`, `image`, `audio`, `movies`, `data` or `software`. |
| `collection` | The identifier of the collection the item goes into. Use the one you were given. |
| `title`, `creator`, `date`, `description`, `subject`, `language` | Description of the item. All optional; fill in what you know. |

For an item with several files, fill in `mediatype`, `collection` and the description on the item's first row; the other rows of that item need only `identifier` and `file` (and `REMOTE_NAME` if you rename that file). Only the first row of an item that has any description is used; description written on its other rows is ignored. Every item needs `mediatype` and `collection`. The dry run (step 5) refuses an item that lacks one of these, and an item whose rows have no metadata at all unless that item already exists on archive.org (rows with only `identifier` and `file` add files to an existing item).

For example, two letters in one item and a photo in another:

| identifier | file | REMOTE_NAME | mediatype | collection | title | creator | date |
|---|---|---|---|---|---|---|---|
| acme-letters-1920 | my-scans/letter-1.pdf | | texts | opensource | Letters 1920 | Acme Society | 1920 |
| acme-letters-1920 | my-scans/letter-2.pdf | | | | | | |
| acme-photo-box1 | my-scans/box1/photo.jpg | box1-photo.jpg | image | opensource | Box 1 photo | | |

Save it as `batch.csv` in CSV format, in the same folder (in Numbers, File > Export To > CSV; in Google Sheets, File > Download > CSV, then move and rename the downloaded file). An Excel file works too: save it as `batch.xlsx` and write `batch.xlsx` in the commands below.

If your files are already named the way the items should be, `ia-cli upload template my-scans -o batch.csv --identifier-from-filename` fills in `identifier` from each file name (without its extension), and `--identifier-from-dirname` from the name of the folder each file is in. Both lower-case the name and turn spaces and other characters into `-` (`My Letter.pdf` gives `my-letter`); a name shorter than 3 characters leaves the identifier empty. Adding `--identifier-prefix acme` to either puts `acme-` in front, giving `acme-letter-1`; on its own, `--identifier-prefix` does nothing.

## 5. Check it without uploading

```sh
ia-cli upload --spreadsheet batch.csv --dry-run
```

This uploads nothing. It checks every row, checks that each collection exists on archive.org, and shows what each item would get:

```
⊘ Dry run — 2 items, 3 files (12 B)

  acme-letters-1920  2 files  7 B
    collection:  opensource
    creator:     Acme Society
    date:        1920
    mediatype:   texts
    title:       Letters 1920
    → letter-1.pdf  3 B  single PUT
    → letter-2.pdf  4 B  single PUT
    https://archive.org/details/acme-letters-1920

  acme-photo-box1  1 file  5 B
    collection:  opensource
    mediatype:   image
    title:       Box 1 photo
    → box1-photo.jpg  5 B  single PUT
    https://archive.org/details/acme-photo-box1

Validation passed.
```

Check the number of items and files, then the names, and **check that every new item shows a `mediatype:` line and a `collection:` line**. An item listed with no metadata lines is one that already exists on archive.org; its files are added to it. If something is wrong it prints `Error:` and the problem instead, for example:

```
Error: config error: batch validation failed:
  acme-photo-box1 (row 4): missing required metadata field: mediatype
```

The lines after the first name each problem:

- `acme-photo-box1 (row 4): missing required metadata field: mediatype`: fill in `mediatype` (or `collection`) on row 4, that item's first row.
- `acme-photo-box1 (row 4): the item does not exist on archive.org and its rows give no metadata; fill in mediatype and collection on row 4`: the item is new, so its first row (here row 4 of the spreadsheet) needs `mediatype`, `collection` and its description.
- `my-scans/letter-9.pdf: No such file or directory (os error 2)`: the file is not where the `file` column says, or you are not in the folder you made the spreadsheet in.

Fix the spreadsheet, save it, and run the dry run again until it ends with `Validation passed.` and every item shows its `mediatype` and `collection`.

## 6. Upload

```sh
ia-cli upload --spreadsheet batch.csv --joblog upload.jsonl
```

It shows progress while it works and prints a line for each item when all its files are done. `--joblog upload.jsonl` keeps a record of each file in `upload.jsonl`. Keep that file: it is what lets you pick up where you left off.

## 7. If it stops

If the upload is interrupted (the computer sleeps, the network drops, you close the window), run the exact same command again from the same folder:

```sh
ia-cli upload --spreadsheet batch.csv --joblog upload.jsonl
```

Files the record shows as done are skipped. Files over 100 MiB are sent in parts, and an interrupted one carries on from the parts already uploaded. A smaller file that was cut off is sent again from the start.

## 8. See what happened

```sh
ia-cli status --joblog upload.jsonl
```

It counts the files and how many succeeded. When all of them did:

```
Job log: upload.jsonl (last updated 0s ago)

  Total files:           3
  ✓ Succeeded:           3 (100.0%)
```

If any failed, it also prints a `✗ Failed:` count and lists each failed file with the reason.

To retry the failures, run the upload command from step 6 again.

New items take a while to appear on archive.org after the upload finishes, while the Archive processes them.

## More

- `ia-cli upload --help` lists every upload option.
- The [upload section of the usage reference](usage.md#ia-upload) is the full reference, including the [spreadsheet rules](usage.md#batch-mode-and-subcommands).
- [Install](install.md) covers what the installer changes on your computer and how to uninstall.
