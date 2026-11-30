A task waiting on a lost daemon transport clears that wait on the first sweep that observes its host answer, and the ready task is visited in that same pass (nucleus#1318, #1321; Spec 066 C2).
