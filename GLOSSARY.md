# Mail file access

See [project language](CONTEXT.md#language) for Scope, Account, Filter and Content Window.

**Scoped file** means a local file selected under a specific directory with its observed file identity. The reader checks the path and the opened file against that identity before using the bytes, then checks the path again. Scope authorization happens before file selection.

**Located message** pairs a scoped EMLX file with the evidence used to select it. When a Message-ID is available, the reader checks the header in the bytes passed to the MIME parser. A file without that header must still match the original selection.
