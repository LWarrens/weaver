-- A symbol relationship is followed only when the name settled on one symbol.
-- Every walk reads this view; the other rows are reported with their candidates
-- (docs/REFACTOR.md D42).
CREATE VIEW resolved_symbol_edges AS
    SELECT * FROM symbol_edges
    WHERE to_id IS NOT NULL
      AND resolution NOT IN ('ambiguous-caller', 'ambiguous-target');
