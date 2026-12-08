import { cachedInstances } from "../../client/web/rust-profile-catalog";
import type { HostCatalog } from "../../shared/host";

export function t3Catalog(providers: readonly unknown[]): HostCatalog {
  return {
    providers: cachedInstances({
      providers: [...providers],
      readAtMs: null,
      status: "current",
    }).map((instance) => instance.provider),
  };
}
