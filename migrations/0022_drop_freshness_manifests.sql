-- freshness_manifests was written on every verified query but never read.
-- Manifests are computed on demand; nothing caches them.
DROP TABLE IF EXISTS freshness_manifests;
