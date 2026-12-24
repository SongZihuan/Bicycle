-- Persist the tool execution trace of an agent turn on its assistant message
-- so the console can render the collapsible chain after reloads.
ALTER TABLE messages ADD COLUMN tool_trace TEXT;
