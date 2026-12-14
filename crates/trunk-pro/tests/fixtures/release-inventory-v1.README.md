Historical producer fixture retained for provenance. The current application resolver uses `update-SHA256SUMS`, not this inventory contract.

# Synthetic release inventory fixture

Generated with `scripts/release_inventory.py` at producer commit
`7f7e4b96e7659ad56aa4180739836fd0cf80e47b` from six files containing
`Synthetic planner fixture bytes for <artifact-id>\n`. The declared/package
version is1.2.3, tagv1.2.3 and sourceCommit40lowercasea characters. These are
synthetic build assertions, not an official release or real source identity.

The pinned producer's assemble and validate functions generated the JSON and
hashed those synthetic bytes. The files are not executable archives; consumer
fixtures never retrieve, extract or execute them. The portable JSON is tested
without importing the producer or requiring its checkout/CI at test runtime.
Keep v1 field/mapping changes coordinated with the independent producer contract.
