namespace FormalSpecs.Smoke

-- Infrastructure smoke test only; not an application requirement.
def bothConfirmed (left right : Bool) : Bool := left && right

theorem bothConfirmed_requires_both (left right : Bool) :
    bothConfirmed left right = true → left = true ∧ right = true := by
  cases left <;> cases right <;> decide

theorem bothConfirmed_allows_confirmed :
    bothConfirmed true true = true := by rfl

end FormalSpecs.Smoke
