import { useEffect, useState } from "react";

import { api } from "../api";

// Reads the server's TT_API_KEY_PREFIX so Client Setup checks keys against the
// configured prefix. Stays undefined while loading or when the request fails.
export function useApiKeyPrefix(): string | undefined {
  const [apiKeyPrefix, setApiKeyPrefix] = useState<string>();

  useEffect(() => {
    let cancelled = false;
    api
      .serverInfo()
      .then((info) => {
        if (!cancelled) setApiKeyPrefix(info.apiKeyPrefix);
      })
      .catch(() => {});
    return () => {
      cancelled = true;
    };
  }, []);

  return apiKeyPrefix;
}
