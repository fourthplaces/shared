-- Parent-child containment edges between known geographic areas (`City -> District -> Region -> Country`).
-- Uses a join table (not a scalar parent column) so multi-county cities (e.g., NYC, Austin, Chicago)
-- keep every valid parent containment edge cleanly without losing ancestry.
CREATE TABLE IF NOT EXISTS places.known_area_parent (
    provider          text NOT NULL,
    child_feature_id  text NOT NULL,
    parent_feature_id text NOT NULL,
    PRIMARY KEY (provider, child_feature_id, parent_feature_id),
    CHECK (child_feature_id <> parent_feature_id),
    FOREIGN KEY (provider, child_feature_id)
        REFERENCES places.known_area (provider, feature_id) ON DELETE CASCADE,
    FOREIGN KEY (provider, parent_feature_id)
        REFERENCES places.known_area (provider, feature_id) ON DELETE CASCADE
);

CREATE INDEX IF NOT EXISTS known_area_parent_parent_idx
    ON places.known_area_parent (provider, parent_feature_id);

-- Backfill containment edges from existing `places.place_area` co-occurrences.
INSERT INTO places.known_area_parent (provider, child_feature_id, parent_feature_id)
SELECT DISTINCT p.provider, child.feature_id, parent.feature_id
  FROM places.place_area child
  JOIN places.place p ON p.id = child.place_id
  JOIN places.place_area parent
    ON parent.place_id = child.place_id
   AND parent.feature_id <> child.feature_id
  JOIN places.known_area kc
    ON kc.provider = p.provider AND kc.feature_id = child.feature_id
  JOIN places.known_area kp
    ON kp.provider = p.provider AND kp.feature_id = parent.feature_id
 WHERE (child.level = 'city' AND parent.level IN ('district', 'region', 'country'))
    OR (child.level = 'district' AND parent.level IN ('region', 'country'))
    OR (child.level = 'region' AND parent.level = 'country')
ON CONFLICT (provider, child_feature_id, parent_feature_id) DO NOTHING;
