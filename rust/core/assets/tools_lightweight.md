## Working with files

Use `find` or `grep` to locate code, then `read` with a focused line range. Use `edit` for existing text and `write` for new files. A whole-file replacement requires `overwrite: true`.

Example: If an `edit` reports matches at lines 24 and 61, read around the intended match and retry with unique surrounding text. Set `replace_all: true` only when every match should change.

Use `view_image` for images and `bash` for checks or work the structured tools cannot do.
