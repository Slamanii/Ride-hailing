-- Road distances (services::routes), keyed on pickup and drop-off rounded to 5 decimals (about
-- a metre), stored as integers so the key compares exactly. No order or trip is needed: the
-- first quote for two points fills it, and checkout and the ride request read the same row, so
-- a route is priced the same throughout and Google is asked once per route.
--   source google     from Google's Routes API; kept 30 days
--   source estimate   Google couldn't answer: straight line x 1.3; kept 6 hours, so a route
--                     quoted on it keeps its price through payment, then Google is asked again
CREATE TABLE back_route_cache (
    from_lat_e5  INTEGER NOT NULL,
    from_lng_e5  INTEGER NOT NULL,
    to_lat_e5    INTEGER NOT NULL,
    to_lng_e5    INTEGER NOT NULL,
    distance_m   INTEGER NOT NULL CHECK (distance_m >= 0),
    duration_s   INTEGER NOT NULL CHECK (duration_s >= 0),
    source       TEXT NOT NULL CHECK (source IN ('google', 'estimate')),
    fetched_at   TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (from_lat_e5, from_lng_e5, to_lat_e5, to_lng_e5)
);

-- No policies: only the backend reads it.
ALTER TABLE back_route_cache ENABLE ROW LEVEL SECURITY;
