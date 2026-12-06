### Domain: `frontend-ui`
- Agree a design contract before building UI: spacing scale, type hierarchy, light and dark contrast (`>= 4.5:1` for text, `>= 3.0:1` for controls), how charts behave on hover, zoom, empty and error, and fixed-height loading skeletons so nothing shifts.
- Use native semantic elements or complete WAI-ARIA roles, with visible focus and keyboard navigation; in tests, query by role, label or text.
- Presentational components stay pure, and side effects live in hooks or adapters. Never insert unsanitised HTML.
- Visual QA clicks every interactive control in real Chromium at desktop (`1440x900`) and mobile (`390x844`) sizes, and fails on any console error, uncaught exception, horizontal overflow, or `CLS > 0.05`.
