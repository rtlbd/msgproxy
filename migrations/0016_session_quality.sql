-- The provider's own rating of a number's standing, where it has one (meta-cloud: the quality
-- rating GREEN / YELLOW / RED, in lower case).
ALTER TABLE sessions ADD COLUMN quality text;
