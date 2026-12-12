# Screen Fix M1 - R6, 2026-12-12

R5 Windows core results: 461 passed, one failed, 23 ignored. R6 updates the PNG pending epoch test to check both ordinary capture without a ban and an explicit prohibition at 120 us for a capture at 150 us. Both paths require one retry and deferred file cleanup. Production code unchanged. R6 static review only.
