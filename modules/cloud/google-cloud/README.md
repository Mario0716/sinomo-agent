# Google Cloud Publications

`module.google-cloud` publishes static websites to a user's Firebase Hosting
project. It adds **Google Cloud Publications** and **Review selected site
draft** to the desktop command palette, and contributes the `publish-site`
agent skill. The browser on the user's device handles sign-in, review and
release. Google serves the resulting HTTPS site independently of Sinomo.

## Configure the desktop OAuth application

The operator registers a **Desktop app** OAuth client in Google Cloud, configures
its Google Auth consent screen and audience, and enables the Firebase Management
API and Firebase Hosting API for the client project. During OAuth app testing,
add the intended Google accounts as test users. Follow Google's
[desktop OAuth setup](https://developers.google.com/identity/protocols/oauth2/native-app).
The publisher requests the `https://www.googleapis.com/auth/firebase` scope.
The Google user must also have permission to list their Firebase projects and
manage Hosting sites, versions and releases in the chosen project.

On each desktop, place the downloaded **installed application client JSON** at:

```text
$SINOMO_DATA_DIR/module/runtime/20mc1w7kg9wygavrqsc2w6g8fx/desktop-oauth-client.json
```

The directory name is the canonical Sinomo ID of `module.google-cloud`.
The default Sinomo data directory is `~/.sinomo`. The file identifies the
OAuth application. Keep service account keys and user credentials elsewhere.
Alternatively, supply the configured desktop client JSON from the **Connect
Google** dialog for a single window.

Build the optional native module with `cargo build -p sinomo-google-cloud`
and activate the verified artifact through the standard
[module lifecycle](../../../docs/developer/extension-points.md#native-modules).
The desktop client and daemon must support the browser-document command effect.
A build alone does not activate or deploy the module.

## Publish, update and take down

1. Ask the agent to prepare the report as a site draft using the `publish-site`
   skill. Select the resulting `.sinomo-site.json` in **Files → SIFS**. Run
   **Review selected site draft** and approve opening that file version.
   Alternatively run **Google Cloud Publications** and choose a local static
   site folder or draft file. A folder must contain `index.html` at its root.
2. Inspect the private preview and expand **Files included** to see exactly
   what will be public. The preview shows local images and styles with scripts
   and external resources disabled. Publication uses the original reviewed
   bytes, including any JavaScript files you included. Sites support up to
   256 static files and 32 MiB before compression.
3. Select **Connect Google** and complete sign-in in the system browser.
   Select a Firebase project. If needed, follow **Set up a Firebase project**
   to create one, then refresh. Sinomo never links a billing account or changes
   the project's pricing plan. Hosting quotas and any charges belong to the
   selected project. An AI subscription is optional.
4. Choose **New site**, review the public address and confirm **Publish site**.
   Use **Copy link** to share it. For an update, choose the existing site and
   review its replacement draft. The URL stays the same.
5. To stop serving a site, choose it under **My publications** and confirm
   **Take down site**. Its Firebase site identity remains available to republish.

Google authorization uses a loopback redirect, PKCE and a random state value.
The user access token stays in the browser window's memory. Reconnect after
expiration or after closing the window. Only sites labelled by this publisher
are offered for updates and take-down. Collaborators with appropriate Google
project access can see their current releases from another desktop.

The release message records the SHA-256 revision of the reviewed path/hash
manifest. Hosting stores a version before it becomes live. An interrupted
upload can leave an unreleased version; review Hosting storage in the Firebase
console to remove versions you no longer need. If a release response is lost,
refresh the project to check the live revision. Coordinate simultaneous
publishers: Firebase's release creation has no compare-and-swap precondition.
See the [Hosting REST deployment protocol](https://firebase.google.com/docs/hosting/api-deploy)
and [Hosting quotas](https://firebase.google.com/docs/hosting/usage-quotas-pricing).

## Verification

`cargo test -p sinomo-google-cloud` checks the module contract.
`node --test modules/cloud/google-cloud/tests/hosting.test.mjs` exercises
snapshot validation, uploads and release handling with fixture responses.
The optional Chromium workflow uses Playwright and intercepts Google requests:

```sh
node modules/cloud/google-cloud/tests/browser.mjs
```

Set `PLAYWRIGHT_MODULE` to a Playwright ES module path or `CHROMIUM_BIN` to
use an installed browser. A live deployment requires a configured OAuth client,
a Google account and explicit publication approval.
