# Bubo implementation plan

1. Harden listener startup, acknowledgements, reconnects, malformed input, session storage and logs. Correct receipt labels, read-only handling and typing state.
2. Keep drafts and outgoing parts in memory per chat. Stage files and GIFs like pasted media. Send attachments and text separately in order, reconcile temporary IDs and retain failed parts. Require confirmation before retrying uncertain delivery.
3. Render one to three standalone emoji without bubbles. Show quotes, date separators, links and system notices. Add KLIPY pages, local favorites and bounded previews. Animate visible GIFs for up to ten seconds per focused viewing session on every power profile.
4. Reuse unchanged GTK rows, cap media cache bytes and extract focused modules. Add inbox unread count, archive browsing and actions, cursor paging, pinned order, local chat and loaded thread search, and keyboard navigation.
5. Run regression tests, Clippy and a build. Check GTK with synthetic data where possible. Verify phone-dependent behavior separately without sending messages or changing a real inbox during automated tests.
