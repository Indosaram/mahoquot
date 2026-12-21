---- MODULE Smoke ----
EXTENDS Naturals

VARIABLE x

Init == x = 0

Next ==
    \/ (x < 3 /\ x' = x + 1)
    \/ (x = 3 /\ x' = 0)

TypeOK == x \in 0..3

Spec == Init /\ [][Next]_x
====
