Final-review batch tasks now run in parallel shards, page work into read-only wave files, recover committed progress after interruption, and publish one reviewed pull request per shard with changes.
Shards with failed items and no commits remain blocked and show the failures in the batch history.
