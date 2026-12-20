# Project memory

## Product intent & audience

- Desktop interview-assistant app: AI coach that listens/helps during interviews, with a main control panel, an always-on-top overlay (Q&A "cheat sheet"/teleprompter), and a mobile companion screen.
- Core promise: "Focus Safe" protection/stealth mode during interviews — this is the flagship feature to surface in UI.
- Setup involves user-provided AI API keys (stored securely; never display or log key values), a resume/study files indexed into chunks, and job context (company/role/Job description).
- Audience is non-technical end users preparing for and sitting in real interviews; user explicitly wants rich, user-friendly UI in both main panel and overlay.

## Brand personality & voice

- Should feel premium, calm, and confidence-inspiring — protective/assistant tone, not a developer tool.
- User reacted against current "interference"-heavy, cramped UI; wants polish and approachability.
- Plain-language labels with tooltips for technical settings (e.g., audio capture, temperature, re-indexing).

## Visual design & UX direction

- Current pain points identified: tiny fonts (10–13px), flat hierarchy, emoji icons instead of real icon set, six+ controls crammed into 480px overlay bottom bar, invisible focus outlines, tiny hit targets, no loading/toast feedback, destructive actions unconfirmed.
- Direction (agreed suggestions, build order pending user choice): shared design foundation (single tokens file for colors/spacing/fonts/buttons across main/overlay/mobile) → toasts + loading states → monochrome consistent icon set → first-run guided checklist (add key → add resume → start) → overlay bottom-bar regrouping (depth left, actions right, pager top) → rest.
- Visual hierarchy: prominent primary Start button; clear section sub-headings; larger "Say This" teleprompter text; card headers and spacing on answer cards.
- Theme handling: theme picker currently only affects overlay; plan to apply themes to the main panel too (currently hard-locked dark).
- Accessibility: visible focus rings, ≥ comfortable hit targets, searchable dropdowns for long lists (models, past sessions, analytics).
- Protection status should be glanceable (colored shield glow/badge), not tiny text.
- One-time hint for collapsed overlay mode ("Click logo to reopen — Alt+D"); hotkey Alt+D toggles overlay.
- Separate opacity slider from model picker in overlay top bar; add reset-to-default.
- Settings/UX structure plan: rename/split "Look & History" into Appearance / Sessions / Settings; dedupe job-info form (single shared context block); move resume/study-file settings into Interview tab; confirmation dialogs for "Clear all files", "Clear session", close; spatially separate close from minimize.

## Decisions, constraints & rationale

- Overlay is a fixed ~480px-wide always-on-top window — layout must stay compact; grouping beats cramming.
- Three screens currently have drifted, duplicated CSS (even accent green differs); consolidating into shared design tokens chosen as first step to make later UI work cheaper and consistent.
- Global hotkeys exist (e.g., Alt+D); keep and document in-UI.
- API keys must never be hardcoded, echoed, or stored in memory; keep secure-storage references only.

## Open questions & assumptions

- User hasn't yet picked which suggestions to implement (or approved "all in recommended order").
- Assumed single shared context block for company/role/JD is acceptable replacing the duplicated form.
- Assumed theme system should extend to main panel; confirm dark-only isn't a hard requirement for stealth aesthetics.