-- Prerequisites belong to the installed add-on, not its base mod (IDs can overlap).
-- Existing installations are preserved; no dependency evidence is invented.
CREATE TABLE addon_dependencies (
    addon_id INTEGER NOT NULL REFERENCES installed_addons(id) ON DELETE CASCADE,
    depends_on_mod_id INTEGER REFERENCES installed_mods(id) ON DELETE SET NULL,
    depends_on_forge_id INTEGER NOT NULL,
    version_id INTEGER NOT NULL,
    version TEXT NOT NULL,
    PRIMARY KEY (addon_id, depends_on_forge_id)
);
CREATE INDEX addon_dependencies_mod ON addon_dependencies(depends_on_mod_id);
