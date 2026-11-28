-- A message is a text (`body`) or a message template (`template`: name, language and
-- components as the provider takes them). Adding a nullable column rewrites nothing.
ALTER TABLE messages ADD COLUMN template jsonb;
