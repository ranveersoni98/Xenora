# AURORA repository research checkpoint

Status: partial, 2026-12-11. The [V78 audit](phoenix-v78-github-audit.md)
records historical head SHAs, licenses, provenance boundaries and earlier
coverage for all eleven requested URLs. This refresh examined repository
metadata and issue/PR indexes, not source code, binaries, attachments or
private interfaces. Repository license metadata does not establish provenance.

All requested repositories were publicly accessible at the metadata check.
`gamingwithhomie/larp` redirects to `larpcity/larp`; `Androtim/MiniVI`
redirects to `Androtim/MiniXS`; `iceboerg00/larp-amd` is a GitHub fork of
`larpcity/larp`. ReVIctory has issue tracking disabled. The default branch
was `main` for each canonical repository. The apparent license was GPL-2.0
for xcl-mac and ScarlettMac and GPL-3.0 for the remainder. Five observed heads
changed since V78: ScarlettMac `cb7f6fa88f6d21bb54e191e4506681c446132b21`,
ReVictory-RDNA3 `c223e9c3b086336a8461d974f3f63bf70b662019`, larpcity
`d5d83e63a85c62970a0ddea78c22e15b499e9d16`, VIctory-xmem
`8ee35728a6fb9b13e3bd3e45c0861f0ee15a3451`, and victory-bogdy
`2c60dc65cb236c1e7bec1a8d48804858537f10aa`. Consult V78 for other pinned
heads; commit dates were not independently refreshed.

Fresh issue and PR indexes were enumerated in both states for xcl-mac,
ScarlettMac, ReVictory-RDNA3, VIctory-xmem, ReVIctory, longroad, MiniXS,
victory-bogdy and larp-amd. Issue endpoint pages can include PRs; counts of
issues exclude them. For larpcity, the open issue index contained 722 issues across 17 API pages;
the closed issue endpoint contained 3,767 mixed issue/PR entries across 38
pages. The open PR index contained 933 entries across 10 pages, and the closed
PR index contained 1,491 across 15. These moving indexes were paginated on
2026-12-11; substantive screening remains partial. Metadata enumeration does not mean the full discussions were
screened. Earlier V78 discussions remain historical evidence, not fresh review.

New substantive review was restricted to VIctory-xmem
[#307](https://github.com/lobomfz/VIctory-xmem/issues/307),
[#325](https://github.com/lobomfz/VIctory-xmem/issues/325), and
[#948](https://github.com/lobomfz/VIctory-xmem/issues/948), including their
comments. Different-key cache locking, worker oversubscription, and pressure
sweeps are reported or hypothesized there; these discussions do not prove the
same behavior in Xenora. A reported wait in #307 did not recur in four paired
launches and was explicitly distinguished from #325. A later #325 comment
reports a stall after a linked change. The #948 discussion reports a later
integrated fix, while a draft isolated-phase result did not establish an
end-to-end fix. None is a measured Xenora optimization.

Further safe discussions: [cache durability #4348](https://github.com/larpcity/larp/issues/4348) and [PR #4355](https://github.com/larpcity/larp/pull/4355) motivate an independent cache audit; [storage-worker #4372](https://github.com/larpcity/larp/issues/4372) motivates failure-path checks. The bounded stale-readability window in [#4361](https://github.com/larpcity/larp/issues/4361) and [PR #4362](https://github.com/larpcity/larp/pull/4362) is unsuitable for Xenora’s precise invalidation requirements. These reports do not establish Xenora defects or speedups.

Outstanding: screen relevant indexes and linked
public discussions including failed changes; record dates, detailed counts,
provenance dispositions, and independent primary references. Exclude
workload-specific reverse engineering and access bypasses. The
[evidence matrix](aurora-evidence.csv) records initial hypotheses and risks.
