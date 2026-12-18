# R17 input publication experiment

The comparison script reconstructs the historical baseline in its temporary copy.
For the installed implementation run the following command directly in the workspace.

```powershell
cargo test -p screen-fix-core --release --lib --features dev-log -- r17_action_ r17_id_only input_revocation r17_pairing_ rotation_ --nocapture --test-threads=1
```

Run tools/test-r17-action.ps1 from the workspace root on Windows. The script applies the patch to a temporary source copy, runs six comparisons and the existing regression filters, and appends the output to action-tests.log.

Current uses the original decisions. FastGate removes the 100 ms floor for keys and certified IME commits. FastControl uses the pending modifier prefix and physical chord. Both enables both switches. Command execution stays outside this fixture. A cursor move counts as ordinary use to keep FIFO order without waiting for Ctrl release. A lone modifier can therefore have a long delay if there is no intervening input.

Each action line lists microseconds from synthetic receipt to Control classification and to the Gate decision in input order. The latter includes suppressed records. The test drives release at arrivals and relevant deadlines with certified progress. No IPC, scheduler, disk or actual UIA timing is included. The comparison covers classifications, decorated rows, synthetic closes and key/button opening timestamps. Action times are original receipt times. Motion uses matched pointer evidence. The test uses the real Gate front decision with scripted focus and IME answers. It checks the confirmed-text waiting predicate separately. Pause and Stop exercise close, synchronization and pending decisions at component level.

A passing diagnostic can show equivalent=false or stale=true. Inspect action_eq for intentional changes in control attribution and action_switch for late notifications. A stale result is a counterexample under the scripted assumptions. It does not measure Windows notification frequency. The switch is relative to key receipt and the lag is relative to the switch. No production setting is changed.
