---
name: publish-site
description: Prepare a private static website for the user to review and publish through Google Cloud Publications.
---
Use the session's authorized workspace tools to read the sources the user chose
and create a file named `<title>.sinomo-site.json`. Include only files intended
for public release. The document contains a title and relative site paths:

```json
{"format":"sinomo-site-v1","title":"My report","files":[{"path":"index.html","text":"<!doctype html><title>My report</title><h1>My report</h1>"}]}
```

Use one of `text` (UTF-8) and `base64` (binary) on each file. Include index.html
at the root and use relative URLs for assets. The user selects the draft in
Files and runs **Review selected site draft** in the command palette. For a
local folder the user can choose **Google Cloud Publications** and pick the
folder in the browser. Describe the result as a private draft until the user
publishes it. For an update the user selects the existing public site.
