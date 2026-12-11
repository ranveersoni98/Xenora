# AURORA repository research checkpoint

Status: partial, 2026-12-11. The [V78 audit](phoenix-v78-github-audit.md)
records historical head SHAs, licenses, provenance boundaries and earlier
coverage for all eleven requested URLs. This refresh examined repository
metadata and issue/PR indexes, not source code, binaries, attachments or
private interfaces. Repository license metadata does not establish provenance.

GitHub API metadata was refreshed on 2026-12-11. The SHA and timestamp are
from the default branch's commit endpoint; timestamps are commit committer dates
in UTC. A license identifier is apparent repository metadata, not file-level
licensing or provenance clearance. The "no parent reported" disposition means
only that GitHub did not report a fork parent; it does not establish independent
ancestry. No repository code or assets were inspected for this refresh.

| Requested input | Canonical repository | Visibility | Branch | Observed head | Commit date (UTC) | Apparent license | Disposition |
| --- | --- | --- | --- | --- | --- | --- | --- |
| utkarshxdev/xcl-mac | [xcl-mac](https://github.com/utkarshxdev/xcl-mac) | public | main | `edfc2354b71a4613ac97bb5d7585f3159c7393f9` | 2026-12-03T18:28:11Z | GPL-2.0 | No parent reported |
| paveledits/ScarlettMac | [ScarlettMac](https://github.com/paveledits/ScarlettMac) | public | main | `cb7f6fa88f6d21bb54e191e4506681c446132b21` | 2026-12-10T17:43:35Z | GPL-2.0 | No parent reported |
| VGLALALA/ReVictory-RDNA3 | [ReVictory-RDNA3](https://github.com/VGLALALA/ReVictory-RDNA3) | public | main | `c223e9c3b086336a8461d974f3f63bf70b662019` | 2026-12-10T22:03:23Z | GPL-3.0 | No parent reported; V78 notes shared ancestry |
| gamingwithhomie/larp | [larpcity/larp](https://github.com/larpcity/larp) | public | main | `c0938a20e810ab105ba81c6784c11bfdf88f7f21` | 2026-12-11T06:42:32Z | GPL-3.0 | Redirect; same canonical repository as last row |
| lobomfz/VIctory-xmem | [VIctory-xmem](https://github.com/lobomfz/VIctory-xmem) | public | main | `8ee35728a6fb9b13e3bd3e45c0861f0ee15a3451` | 2026-12-11T03:15:32Z | GPL-3.0 | No parent reported; V78 notes shared ancestry |
| ReTerryDavis/ReVIctory | [ReVIctory](https://github.com/ReTerryDavis/ReVIctory) | public | main | `dd307da3d8d33d38b29e1eb2dabd3cb9c9ac0967` | 2026-12-09T06:23:42Z | GPL-3.0 | No parent reported; issue tracking disabled |
| Lesloo/longroad | [longroad](https://github.com/Lesloo/longroad) | public | main | `f1b255c090e9671365033f7b421c43868ba6a446` | 2026-12-05T11:33:31Z | GPL-3.0 | No parent reported |
| Androtim/MiniVI | [Androtim/MiniXS](https://github.com/Androtim/MiniXS) | public | main | `8a58d63b2cd66435ad793b5ccfa008dedda8e1a0` | 2026-12-09T12:25:56Z | GPL-3.0 | Redirect |
| ByBogdy/victory-bogdy | [victory-bogdy](https://github.com/ByBogdy/victory-bogdy) | public | main | `2c60dc65cb236c1e7bec1a8d48804858537f10aa` | 2026-12-10T17:39:22Z | GPL-3.0 | No parent reported |
| iceboerg00/larp-amd | [larp-amd](https://github.com/iceboerg00/larp-amd) | public | main | `6b5c936a56d376f6b3d24225be9cd855eae73b5a` | 2026-12-08T09:21:28Z | GPL-3.0 | GitHub fork of larpcity/larp |
| larpcity/larp/issues | [larpcity/larp](https://github.com/larpcity/larp) | public | main | `c0938a20e810ab105ba81c6784c11bfdf88f7f21` | 2026-12-11T06:42:32Z | GPL-3.0 | Same canonical repository as gamingwithhomie/larp |

The V78 audit explains provenance constraints and excludes incompatible runtime
paths and potentially unauthorized source material. Repository metadata and
public access are not permission to copy an implementation or inspect suspect
assets. Issue and PR discussion coverage remains partial.

Fresh issue and PR indexes were enumerated in both states for xcl-mac,
ScarlettMac, ReVictory-RDNA3, VIctory-xmem, ReVIctory, longroad, MiniXS,
victory-bogdy and larp-amd. Issue endpoint pages can include PRs; counts of
issues exclude them. For larpcity, the open issue index contained 722 issues across 17 API pages;
the closed issue endpoint contained 3,767 mixed issue/PR entries across 38
pages. The open PR index contained 933 entries across 10 pages, and the closed
PR index contained 1,491 across 15. These moving indexes were paginated on
2026-12-11; substantive screening remains partial. Metadata enumeration does not mean the full discussions were
screened. Earlier V78 discussions remain historical evidence, not fresh review.

New VIctory-xmem substantive review was restricted to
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

## Additional larpcity performance discussions

On 2026-12-11, two reviewers screened selected general performance, cache,
allocation, submission and synchronization discussions. Coverage remains
partial; no code, attachments or workload-specific assets were inspected.

- [#3741](https://github.com/larpcity/larp/issues/3741) and [#3756](https://github.com/larpcity/larp/pull/3756) discuss fixed-size bookkeeping allocations, with a Windows CPU replay and seven samples, not GPU frame timing. Profile Xenora's own allocation costs first.
- [#4379](https://github.com/larpcity/larp/issues/4379) reports cache bookkeeping overhead, an incorrect direct-mapping experiment and an unbuilt GPU gather proposal. It does not establish a universal caching result.
- [#681](https://github.com/larpcity/larp/issues/681) and [#888](https://github.com/larpcity/larp/pull/888) discuss submission preparation; an earlier publication race was challenged and the latest single comparison was considered inconclusive. Require exact invalidation and independently checked concurrency.
- [#468](https://github.com/larpcity/larp/issues/468) reports an orphan-cleanup experiment that did not explain observed growth. Measure live bytes, retained capacity and process footprint separately. [#795](https://github.com/larpcity/larp/pull/795) and [#826](https://github.com/larpcity/larp/pull/826) are closed; their performance and lifetime claims are unverified.
- [#464](https://github.com/larpcity/larp/pull/464) discusses removing a synchronous drain, with a reviewer questioning safety. Measure waits and prove in-flight ownership before changing synchronization.
- [#3003](https://github.com/larpcity/larp/issues/3003) reports similar median but worse p99 presentation intervals under differing conditions. [#3976](https://github.com/larpcity/larp/issues/3976) reports pacing options did not measurably improve pacing and was closed as a duplicate. [#4006](https://github.com/larpcity/larp/issues/4006) was also closed as a duplicate; closure does not establish a fix. Measure completed and presented frames separately on original workloads.

Additional streaming discussions reinforce measurement boundaries:
[discussion #3915](https://github.com/larpcity/larp/discussions/3915) reports
pool refusals in a run with confounded quality settings; saturation alone does
not establish the frame-time cause. [#4388](https://github.com/larpcity/larp/issues/4388)
reports copy costs on a discrete-GPU host, not Apple unified memory.
[PR #641](https://github.com/larpcity/larp/pull/641) discusses fragmentation
and [PR #642](https://github.com/larpcity/larp/pull/642) bounded idle caches;
closed status does not prove either approach effective. [PR #2231](https://github.com/larpcity/larp/pull/2231)
discusses streaming completion behavior, but its mixed history prevents
attributing all listed tests to that change. Original Xenora experiments must
measure completed bytes, refusals and tail latency, preserve existing
cancellation/completion semantics, and prove ownership before reuse.

Another title-metadata search screened benchmark, mutex, contention,
regression, latency and batch terms (first page, up to 30 each), followed by
selected public discussions. Coverage is still partial. In
[#2556](https://github.com/larpcity/larp/issues/2556), a previously bundled
locking change fell within spread when isolated on a newer base; a separate
retention trial raised memory concerns, and reducing background CPU work was
reported to worsen GPU-bound frame time. These are reasons to measure both
retained memory and end-to-end latency, not Xenora results.
[#1861](https://github.com/larpcity/larp/issues/1861) describes a cold cache
rebuild after a producer change; audit semantic cache identity and separate
cold from warm measurements. [#663](https://github.com/larpcity/larp/issues/663)
discusses alternating runs and cache-state confusion, including a silently
ignored setting. Its workload-specific material was not used.
[#5458](https://github.com/larpcity/larp/issues/5458) and
[PR #5270](https://github.com/larpcity/larp/pull/5270),
[PR #5284](https://github.com/larpcity/larp/pull/5284), and
[PR #5385](https://github.com/larpcity/larp/pull/5385) report benchmark-data
boundary and encoding concerns; independently test Xenora's own report inputs.
