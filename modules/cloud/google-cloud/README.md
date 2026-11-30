# Google Cloud Publications

`module.google-cloud` publishes static websites to a user's Firebase Hosting
project. **Cloud Resources** manages those sites inside the Sinomo desktop.
**Google Cloud Publications** and **Review selected site draft** open the
publisher. The module contributes the `publish-site` and `manage-hosting`
agent skills. Google serves the resulting HTTPS site independently of Sinomo.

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

## Manage resources inside Sinomo

Open **Cloud Resources** in the desktop command palette, or add the **Cloud
Resources** workspace panel from the dock. Connect Google in the system browser
and return to the panel. The dashboard lists Hosting sites for the selected
Firebase project and their last confirmed live release. **Refresh** checks Google
directly. A failed refresh shows its error and the last check time. Reconnect
after authorization expires. These controls work without a model provider.

**Take offline** disables serving and retains the Hosting site and its versions.
**Restore** serves the reviewed previous version again. **Delete permanently**
requires entering the site ID; it is available only for additional Firebase
Hosting sites. Google retains the default site. Actions require the user's
Google IAM permissions. The dashboard reads the current ownership and release
before a change and refreshes inventory afterward.

Sites created by this publisher carry the Sinomo cluster identity (or node
identity for a standalone daemon) and a resource ID in their Firebase labels.
Existing Sinomo sites without an owner are listed for explicit **Adopt site**.
Adoption updates their labels without changing the live version. Sites owned by
another cluster stay outside this inventory. Users with sufficient Google IAM
permissions can change labels externally; coordinate simultaneous administrators.

The panel runs in the desktop's isolated webview. Install the configured desktop
OAuth client on the viewing device. The manual connection keeps its access token in panel memory and sends it to the
module for each requested operation. The Rust module calls Firebase and discards
the manual credential after each call. Closing or reloading the panel ends the
connection. On Linux the embedded desktop webview requires an X11 session
(or running the desktop client through XWayland). Publishing and draft review
also remain available through the existing system-browser commands.

## Give agents unattended access

1. Keep the Sinomo daemon with the active Google Cloud module running on the
   node that will manage the site. Install the same desktop OAuth client
   JSON there at the module path above. The module uses this client for Google
   authorization and refresh.
2. In **Cloud Resources**, connect Google and find the site. Choose **Agent
   access…**. Inspection is included. Select each additional action an agent
   may perform: **Take offline**, **Restore**, or **Permanently delete**.
   Google only permits deletion of additional Hosting sites.
3. Select **Continue**, then **Authorize with Google**. The module exchanges
   the single-use browser authorization code and checks the site's ownership
   in Google before saving the grant. The Google account must have Hosting
   permissions. Changing the selected actions requires another authorization.
4. An agent with permission to call the module can list grants and use the
   approved actions on that node after the desktop closes. Each change checks
   the site's resource identity and the live release the agent inspected.
   Keep the daemon running independently of the desktop for this to work.
5. Under **Unattended agent access**, choose **Revoke access** to remove the
   site's saved credential on that node. This works while signed out of Google
   in the panel. If Google revokes or expires the credential, authorize the
   site again. Revoking the OAuth app in your Google Account can affect
   multiple site grants.

Enroll and unlock the hosting node's vault before authorizing a site. Approve
the active Google Cloud module image with the content hash shown by the module
loader.

```sh
sinomo vault approve-module module.google-cloud "$MODULE_HASH"
```

The grant store keeps site identities, allowed operations and opaque vault
references. The vault holds the renewable Google credentials. The module checks
site permissions and the credential executor verifies the site's Google labels
and reviewed release before applying a change. Agents receive the result.
Use **Move to vault** for an existing grant. Historical database backups can
contain the old Google token and should be protected or retired.

For a reviewed upgrade, pass `--replace "$PREVIOUS_HASH"` with the new hash
to keep the same private namespace. A fresh approval starts a separate
namespace. Use `sinomo vault revoke-module module.google-cloud` to withdraw
this node's approval. Google Account controls handle upstream revocation.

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
The browser retains the manual access token for this window and submits reviewed
publication requests to the module. An approved release can finish after the
window closes. Reconnect after expiration or after closing the window. Only
sites claimed by this cluster are offered for updates and take-down.
Adopt older Sinomo sites in **Cloud Resources** first. Collaborators with appropriate Google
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

`cargo test -p sinomo-google-cloud` checks the native grant, OAuth, Firebase and publication contracts.
`node --test modules/cloud/google-cloud/tests/*.test.mjs` checks the browser’s reviewed snapshot and attachment encoding.
The optional Chromium workflows use Node.js and Playwright to exercise the
webview with a Rust test driver and a local Google fixture.

```sh
node modules/cloud/google-cloud/tests/browser.mjs
node modules/cloud/google-cloud/tests/dashboard.mjs
```

Set `PLAYWRIGHT_MODULE` to a Playwright ES module path or `CHROMIUM_BIN` to
use an installed browser. A live deployment requires a configured OAuth client,
a Google account and explicit publication approval.
