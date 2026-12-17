import Std

/-!
Host readiness model, checked before the Linux host implementation is changed.

Each live interest owns its own duplicated descriptor (the registration key),
even when several interests refer to the same open file description. Removing
one key must not remove another interest. A wake is a coalescing notification;
returning from the OS wait transfers the obligation to the executor's next
poll. Cancellation never rolls back bytes already accepted or changes any
application protocol authority.

The signal policy restores the calling thread's original mask, preserves a
SIGPIPE that was already pending, and consumes a new SIGPIPE on EPIPE before
unblocking it. The model assumes no unrelated concurrent SIGPIPE delivery.

These are model theorems, not a Rust/FFI refinement proof. OS descriptor
duplication, epoll/eventfd/timerfd/pidfd semantics, atomic eventfd consumption,
POSIX thread-local signal masking and Rust Waker ownership remain trusted.
Linux tests exercise wake-before-wait, retained Wakers, independent same-source
registrations, cancellation/rebinding, pipe SIGPIPE and child exit races.
-/
namespace HibanaRuntime.HostReadiness

structure Registration where
  source : Nat
  writing : Bool
  deriving DecidableEq

abbrev Registrations := Nat → Option Registration

def remove (entries : Registrations) (key : Nat) : Registrations :=
  fun other => if other = key then none else entries other

def install (entries : Registrations) (key : Nat) (value : Registration) : Registrations :=
  fun other => if other = key then some value else entries other

theorem cancellation_removes_only_owned_key (entries : Registrations) (key : Nat) :
    remove entries key key = none := by
  simp [remove]

theorem cancellation_preserves_other_keys (entries : Registrations) (key other : Nat)
    (different : other ≠ key) : remove entries key other = entries other := by
  simp [remove, different]

theorem cancellation_cannot_install (entries : Registrations) (key other : Nat)
    (value : Registration) (present : remove entries key other = some value) :
    entries other = some value := by
  by_cases same : other = key
  · simp [remove, same] at present
  · simpa [remove, same] using present

theorem repeated_cancellation_is_idempotent (entries : Registrations) (key : Nat) :
    remove (remove entries key) key = remove entries key := by
  funext other
  by_cases same : other = key <;> simp [remove, same]

theorem install_preserves_independent_interest
    (entries : Registrations) (key other : Nat) (value : Registration)
    (different : other ≠ key) : install entries key value other = entries other := by
  simp [install, different]

-- Identity is the owned registration descriptor, not the common source.
theorem same_source_waits_are_independent (entries : Registrations)
    (first second source : Nat) (different : second ≠ first) :
    remove
      (install (install entries first ⟨source, false⟩) second ⟨source, false⟩)
      first second = some ⟨source, false⟩ := by
  simp [remove, install, different]

theorem rebind_removes_old_key_and_installs_new
    (oldQueue newQueue : Registrations) (oldKey newKey : Nat)
    (value : Registration) :
    remove oldQueue oldKey oldKey = none ∧
      install newQueue newKey value newKey = some value := by
  simp [remove, install]

structure WakeState where
  pending : Bool
  repoll : Bool
  debt : Bool

def signal (s : WakeState) : WakeState := { s with pending := true, debt := true }
def returnFromWait (s : WakeState) : WakeState := { s with pending := false, repoll := true }
def finishPoll (s : WakeState) : WakeState := { s with repoll := false, debt := false }

def Covered (s : WakeState) : Prop :=
  s.debt = true → s.pending = true ∨ s.repoll = true

inductive WakeStep : WakeState → WakeState → Prop where
  | signal (s) : WakeStep s (signal s)
  | wait (s) : WakeStep s (returnFromWait s)
  | poll (s) : WakeStep s (finishPoll s)

theorem each_wake_is_pending_or_owed_a_poll (s t : WakeState)
    (_before : Covered s) (step : WakeStep s t) : Covered t := by
  cases step <;> simp [Covered, signal, returnFromWait, finishPoll]

theorem coalescing_wakes_preserves_poll_obligation (s : WakeState) :
    signal (signal s) = signal s := by
  rfl

theorem wake_before_wait_is_delivered_to_next_poll (s : WakeState) :
    (returnFromWait (signal s)).repoll = true ∧
      Covered (returnFromWait (signal s)) := by
  simp [returnFromWait, signal, Covered]

theorem wake_after_wait_remains_pending (s : WakeState) :
    (signal (returnFromWait s)).pending = true := by
  rfl

def advance (steps : List (WakeState → WakeState)) (s : WakeState) : WakeState :=
  steps.foldl (fun state step => step state) s

theorem arbitrary_trace_preserves_wake_coverage
    (steps : List (WakeState → WakeState))
    (valid : ∀ step ∈ steps, ∀ s, WakeStep s (step s))
    (s : WakeState) (initial : Covered s) : Covered (advance steps s) := by
  induction steps generalizing s with
  | nil => exact initial
  | cons step rest ih =>
    apply ih (by intro f hf; exact valid f (List.mem_cons_of_mem step hf))
    exact each_wake_is_pending_or_owed_a_poll s (step s) initial
      (valid step (List.mem_cons_self) s)

-- Each owner retains duplicated OS handles. Dropping the entry-point's
-- handles does not destroy a queue retained by a Waker or Interest.
theorem retained_handle_keeps_queue_alive (wakers interests : Nat)
    (retained : 0 < wakers + interests) :
    0 < (1 + wakers + interests) - 1 := by
  omega

-- Nonnegative Unix fds fit in 31 bits. A 64-bit Waker data pointer carries
-- their integer representation only; it is never dereferenced as an address.
def packDescriptors (poll wake : Nat) : Nat := poll * 4294967296 + wake

theorem packed_descriptors_round_trip (poll wake : Nat)
    (bounded : wake < 4294967296) :
    packDescriptors poll wake / 4294967296 = poll ∧
      packDescriptors poll wake % 4294967296 = wake := by
  unfold packDescriptors
  omega

theorem packed_descriptors_fit_in_64_bits (poll wake : Nat)
    (pollFd : poll < 2147483648) (wakeFd : wake < 2147483648) :
    packDescriptors poll wake < 18446744073709551616 := by
  unfold packDescriptors
  omega

theorem packed_descriptor_identity_is_injective (poll1 wake1 poll2 wake2 : Nat)
    (bounded1 : wake1 < 4294967296) (bounded2 : wake2 < 4294967296)
    (same : packDescriptors poll1 wake1 = packDescriptors poll2 wake2) :
    poll1 = poll2 ∧ wake1 = wake2 := by
  have first := packed_descriptors_round_trip poll1 wake1 bounded1
  have second := packed_descriptors_round_trip poll2 wake2 bounded2
  rw [same] at first
  omega

structure Host (Authority : Type) where
  registrations : Registrations
  accepted : List Nat
  authority : Authority

def cancel {Authority : Type} (s : Host Authority) (key : Nat) : Host Authority :=
  { s with registrations := remove s.registrations key }

theorem cancellation_preserves_accepted_prefix {Authority : Type}
    (s : Host Authority) (key : Nat) : (cancel s key).accepted = s.accepted := by
  rfl

theorem cancellation_does_not_advance_protocol {Authority : Type}
    (s : Host Authority) (key : Nat) : (cancel s key).authority = s.authority := by
  rfl

def consumeSigpipe (previouslyPending brokenPipe : Bool) : Bool :=
  !previouslyPending && brokenPipe

def remainingSigpipe (previouslyPending brokenPipe : Bool) : Bool :=
  if consumeSigpipe previouslyPending brokenPipe then false
  else previouslyPending || brokenPipe

theorem preexisting_signal_is_never_consumed (brokenPipe : Bool) :
    consumeSigpipe true brokenPipe = false ∧
      remainingSigpipe true brokenPipe = true := by
  simp [consumeSigpipe, remainingSigpipe]

theorem new_broken_pipe_signal_is_consumed :
    consumeSigpipe false true = true ∧ remainingSigpipe false true = false := by
  decide

theorem successful_write_does_not_consume_signal (pending : Bool) :
    consumeSigpipe pending false = false ∧ remainingSigpipe pending false = pending := by
  cases pending <;> decide

abbrev Mask := Nat → Bool
def blockSignal (mask : Mask) (signal : Nat) : Mask :=
  fun other => if other = signal then true else mask other

theorem temporary_block_preserves_other_signals (mask : Mask)
    (signal other : Nat) (different : other ≠ signal) :
    blockSignal mask signal other = mask other := by
  simp [blockSignal, different]

-- Restoring the saved mask is not an unconditional SIG_UNBLOCK.
def restoreMask (saved _temporary : Mask) : Mask := saved

theorem original_mask_is_restored_exactly (mask : Mask) (signal : Nat) :
    restoreMask mask (blockSignal mask signal) = mask := by
  rfl

#print axioms cancellation_removes_only_owned_key
#print axioms cancellation_preserves_other_keys
#print axioms cancellation_cannot_install
#print axioms repeated_cancellation_is_idempotent
#print axioms install_preserves_independent_interest
#print axioms same_source_waits_are_independent
#print axioms rebind_removes_old_key_and_installs_new
#print axioms each_wake_is_pending_or_owed_a_poll
#print axioms coalescing_wakes_preserves_poll_obligation
#print axioms wake_before_wait_is_delivered_to_next_poll
#print axioms wake_after_wait_remains_pending
#print axioms arbitrary_trace_preserves_wake_coverage
#print axioms retained_handle_keeps_queue_alive
#print axioms packed_descriptors_round_trip
#print axioms packed_descriptors_fit_in_64_bits
#print axioms packed_descriptor_identity_is_injective
#print axioms cancellation_preserves_accepted_prefix
#print axioms cancellation_does_not_advance_protocol
#print axioms preexisting_signal_is_never_consumed
#print axioms new_broken_pipe_signal_is_consumed
#print axioms successful_write_does_not_consume_signal
#print axioms temporary_block_preserves_other_signals
#print axioms original_mask_is_restored_exactly

end HibanaRuntime.HostReadiness
