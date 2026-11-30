---
name: manage-hosting
description: Inspect and manage explicitly delegated Firebase Hosting sites using the Google Cloud module.
---
Use the module RPC tools on the node where the user enabled agent access.
Call `module_rpc_google_cloud_cloud_hosting_list` with empty input to list the
grants and permitted actions. Set the tool's top-level `target_node_id` to
the enrolled node shown in Cloud Resources or returned as `nodeId` by list.
Use that same target for subsequent calls. Inspect the target using its project number, site
ID and resource identity. For a change, include the exact `expectedRelease`
from that inspection (null for a site with no release). To restore, also pass
the returned `restorableVersion`. Deletion requires the delete grant and
`confirmSite` equal to the site ID. Use routes for `inspect`, `offline`,
`restore` and `delete` in the same namespace. Put the fields in the tool's
`input` object. If the result is uncertain, inspect again before retrying.
If access is unavailable or needs reconnection, tell the user which site and
operation need attention in Cloud Resources.
