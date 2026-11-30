A service restart no longer parks tasks. While the new service waits for a host to connect (up to five minutes), the host reads `unknown` and its tasks keep their state; nothing is written for them.
