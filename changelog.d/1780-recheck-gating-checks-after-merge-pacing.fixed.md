Merge writes now revalidate gating checks in the same GitHub account turn after
write pacing, before claiming an attempt or sending `PUT /merge`, so fallback or
required checks that turn pending, failing or unknown during the account wait no
longer merge on stale preflight evidence.
