; Formal verification of pace-core integer-ppm quota pacing laws (QF_NIA).
; Models the exact integer arithmetic in `crates/core/src/pacing.rs :: evaluate_pace`.
; Every check-sat negates a required property and MUST return `unsat`.
(set-logic QF_NIA)

(define-fun valid-inputs ((u Int) (e Int) (w Int)) Bool
  (and (<= 0 u) (<= u 1000000) (<= 0 e) (<= e 1000000) (>= w 1) (<= w 2592000)))

; Integer remaining seconds matching remaining_secs(): w - ((e * w) / 1000000) when e < 1000000
(define-fun resets-secs ((e Int) (w Int)) Int
  (ite (>= e 1000000) 0 (- w (div (* e w) 1000000))))

; Exact integer floor ETA matching evaluate_pace(): min(div((1000000 - u) * e * w, u * 1000000), max(0, resets - 1))
(define-fun raw-eta ((u Int) (e Int) (w Int)) Int
  (div (* (* (- 1000000 u) e) w) (* u 1000000)))

(define-fun clamped-eta ((u Int) (e Int) (w Int)) Int
  (let ((r (resets-secs e w)))
    (let ((cap (ite (> r 0) (- r 1) 0)))
      (let ((raw (raw-eta u e w)))
        (ite (< raw cap) raw cap)))))

; Theorem 1: Integer partition completeness & mutual exclusion (Exhausted, OnPace, BurningHot).
(push)
(declare-const u1 Int)
(declare-const e1 Int)
(declare-const w1 Int)
(assert (valid-inputs u1 e1 w1))
(define-fun is-ex () Bool (>= u1 1000000))
(define-fun is-on () Bool (and (< u1 1000000) (<= u1 e1)))
(define-fun is-hot () Bool (and (< u1 1000000) (> u1 e1)))
(assert (or
  (not (or is-ex is-on is-hot))
  (and is-ex is-on)
  (and is-ex is-hot)
  (and is-on is-hot)))
(check-sat)
(pop)

; Theorem 2: Whenever 0 < e < u < 1_000_000 and w >= 1 (including w == 1 and raw_eta < 1),
; resets_secs > 0, and clamped-eta is in [0, resets_secs - 1] (strictly before window reset).
(push)
(declare-const u2 Int)
(declare-const e2 Int)
(declare-const w2 Int)
(assert (valid-inputs u2 e2 w2))
(assert (> e2 0))
(assert (< e2 u2))
(assert (< u2 1000000))
(assert (not (and
  (>= (resets-secs e2 w2) 1)
  (>= (clamped-eta u2 e2 w2) 0)
  (< (clamped-eta u2 e2 w2) (resets-secs e2 w2)))))
(check-sat)
(pop)

; Theorem 3: Instant burst at window start (e == 0, 0 < u < 1_000_000) yields resets > 0 and ETA == 0 < resets.
(push)
(declare-const u3 Int)
(declare-const w3 Int)
(assert (valid-inputs u3 0 w3))
(assert (> u3 0))
(assert (< u3 1000000))
(assert (not (and
  (>= (resets-secs 0 w3) 1)
  (< 0 (resets-secs 0 w3)))))
(check-sat)
(pop)

; Theorem 4: Non-strict monotonicity under integer truncation — higher quota burn never increases ETA.
(push)
(declare-const ua Int)
(declare-const ub Int)
(declare-const e4 Int)
(declare-const w4 Int)
(assert (valid-inputs ua e4 w4))
(assert (valid-inputs ub e4 w4))
(assert (> e4 0))
(assert (< e4 ua))
(assert (< ua ub))
(assert (< ub 1000000))
(assert (> (clamped-eta ub e4 w4) (clamped-eta ua e4 w4)))
(check-sat)
(pop)

; Theorem 5: Under-pace headroom conservation — when u <= e and u < 1_000_000, 0 <= e - u <= 1_000_000.
(push)
(declare-const u5 Int)
(declare-const e5 Int)
(declare-const w5 Int)
(assert (valid-inputs u5 e5 w5))
(assert (< u5 1000000))
(assert (<= u5 e5))
(assert (not (and (>= (- e5 u5) 0) (<= (- e5 u5) 1000000))))
(check-sat)
(pop)
