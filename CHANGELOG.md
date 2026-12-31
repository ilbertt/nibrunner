# Changelog

## [2026.12.5] - 2026-12-30

### Features

- **proxy:** Support HTTP Basic authentication per app (#473)

### Fixes

- **proxy:** Allow idle sleep while legacy HTTP workers drain (#475)

## [2026.12.4] - 2026-12-28

### Features

- Enable activation groups on configured hosts (#469)
- Rotate eligible guests on demand at the activation group limit (#467)
- **proxy:** Notify the host when an app finishes serving requests (#460)
- **metrics:** Measure activation queue depth and capacity wait time (#465)
- **report:** Keep the latest activation refusal with its deployment (#464)
- **report:** Show waiting activations and current capacity blockers (#458)
- Queue distinct activations in FIFO order until capacity changes (#452)
- **proxy:** Return retryable responses for full and expired activation queues (#451)
- **config:** Bound activation group waits and queue lengths (#450)
- Reclaim excess group capacity with guarded LRU and FIFO suspension (#448)
- **proxy:** Retain the latest completed request time across workers (#447)
- Track readiness separately for each guest activation (#446)
- **report:** Expose group occupancy and distinguish disabled support (#444)
- **protocol:** Describe activation group capabilities and scheduling state (#443)
- Keep group-deferred deployments pending and routable (#439)
- Reserve activation group capacity across boots and restores (#438)
- **report:** Distinguish deployments waiting for activation group capacity (#435)
- **proxy:** Hold suspension leases over worker control sockets (#434)
- **proxy:** Reserve an idle app against new HTTP requests (#433)
- **protocol:** Declare host-local activation groups and eviction constraints (#425)
- **report:** Retain deployment readiness across guest restarts (#424)

### Fixes

- Protect capacity transfers against competing starts (#461)
- Recover on-request guests after interrupted snapshot restores (#463)
- Recheck eviction order when a request finishes during selection (#455)
- **volumes:** Reserve activation capacity before waking a migration source (#441)
- Recheck the current deployment and policy before sleeping a guest (#442)
- Reserve HTTP routes across workers before idle snapshots (#436)
- Retain guest ownership while process status is unavailable (#431)
- **vm:** Distinguish unknown ownership from an absent guest (#430)
- **protocol:** Reject ambiguous activation groups and impossible running limits (#429)
- **vm:** Reap untracked guests when launch records cannot be saved (#428)
- Finish guest restores after the requesting client disconnects (#427)
- **vm:** Wait for confirmed process exit after a forced stop (#422)
- Retain guest ownership when a stop fails (#421)
- Serialize export checkpoint creation with guest suspension (#419)
- Protect guest directory listings through wake and read (#418)

### Performance

- Notify only activation queues affected by a capacity change (#454)

### Refactoring

- Distinguish excess occupancy from incoming activation demand (#459)

### Maintenance

- **guest:** Wait for customer fixture routes before writing (#456)

## [2026.12.3] - 2026-12-22

### Features

- **metrics:** Meter private guest sockets (#416)

## [2026.12.2] - 2026-12-15

### Features

- Keep guest DNS available when UDP egress is blocked (#414)

## [2026.12.1] - 2026-12-14

### Features

- Deny forwarded guest UDP egress by destination port (#411)
- Deny forwarded guest TCP egress by destination port (#410)
- **Breaking:** Require explicit network egress configuration (#409)

### Maintenance

- Cover UDP egress with Linux packet flows (#412)

## [2026.12.0] - 2026-12-01

### Fixes

- Acknowledge flushes on immutable export checkpoints (#405)
- Recheck blocked volume removal after a desired state change (#404)

## [2026.11.18] - 2026-11-29

### Fixes

- Retry KVM entry failures before failing deployments (#402)

## [2026.11.17] - 2026-11-25

### Features

- **volumes:** Retry rejected migrations with corrected writer settings (#396)
- **volumes:** Probe the destination writer before stopping the source (#393)

### Fixes

- **volumes:** Release failed placements on withdrawal or deletion (#400)
- **volumes:** Serve the committed disk while shared cleanup retries (#399)
- **volumes:** Recover the shared source on pre-commit cutover failure (#395)
- **volumes:** Serve the shared disk during migration preflight (#394)

### Maintenance

- **guest:** Verify shared data survives invalid bucket credentials (#397)

## [2026.11.16] - 2026-11-25

### Features

- **volumes:** Retire shared checkpoints after customer bucket cutover (#389)
- **volumes:** Migrate a shared disk to its requested customer writer (#388)
- **volumes:** Copy and verify detached images between ZeroFS writers (#387)

### Maintenance

- **guest:** Exercise sleeping volume migration during a writer outage (#391)

## [2026.11.15] - 2026-11-24

### Features

- **report:** Retain a sanitized boot failure across retry exhaustion (#382)
- **metrics:** Report outbound connections per app (#385)
- **volumes:** Run and recover customer disks on dedicated ZeroFS writers (#373)
- **volumes:** Stage durable customer writer configurations by app (#372)
- **volumes:** Bind customer NBD attachments to their writer and export (#371)
- **install:** Install isolated per-app ZeroFS service templates (#376)
- **protocol:** Recognize explicit customer volume storage (#369)

### Fixes

- **proxy:** Bind cold HTTP listeners in the serving worker (#381)
- **reconcile:** Commit desired state before acknowledging its revision (#380)
- **host:** Refuse startup when persisted ownership is unreadable (#379)

### Refactoring

- **exports:** Open checkpoint readers through the owning volume backend (#368)
- **volumes:** Identify the app whose filesystem must flush (#367)

### Documentation

- **volumes:** Document customer bucket ownership and independent recovery (#377)

### Maintenance

- **volumes:** Recover a guest disk independently from its S3 bucket (#374)

## [2026.11.14] - 2026-11-19

### Features

- **proxy:** **Breaking:** Require public addresses for JWKS endpoints (#365)

## [2026.11.13] - 2026-11-18

### Features

- **access:** **Breaking:** Derive JWT algorithms from trusted signing keys (#363)

## [2026.11.12] - 2026-11-13

### Features

- Manage detached HTTP proxy worker handoff (#359)
- Expose boot-slot queue metrics (#358)
- **metrics:** Expose HTTP worker metric snapshots (#357)

### Fixes

- Keep HTTP listeners across daemon restarts (#361)
- Provide a default guest executable search path (#360)
- Reserve startup polling for starting instances (#356)
- Skip format-time discard on ZeroFS NBD volumes (#355)
- Serialize reconciliation with request wakes (#354)

## [2026.11.11] - 2026-11-12

### Fixes

- Queue HTTP wakes when VM start slots are busy (#350)
- Defer health probes until guest initialization finishes (#351)

### Performance

- Use zstd fast mode for layer images (#352)

## [2026.11.10] - 2026-11-12

### Fixes

- Fail closed when tenant isolation cannot be verified (#348)

## [2026.11.9] - 2026-11-12

### Fixes

- Queue cron wakes while VM start slots are busy (#346)

## [2026.11.8] - 2026-11-12

### Features

- Run the HTTP proxy worker in its own process (#343)
- Serve HTTP through a transferable proxy worker (#340)
- Add the HTTP proxy worker control client (#337)
- **metrics:** Measure guest startup through readiness (#344)
- Expose guest startup checkpoints over vsock (#341)
- **metrics:** Measure guest clock handshake phases (#339)
- **metrics:** Measure cold VM boot phases (#334)
- **metrics:** Measure layer preparation phases (#332)
- Transfer HTTP listeners between processes (#329)
- **cron:** Preserve guest execution channels in a worker (#326)

### Fixes

- Coordinate HTTP log rotation across proxy workers (#333)
- **cron:** Keep running jobs alive across daemon restarts (#327)
- **logs:** Coordinate rotation across log writers (#325)

### Performance

- Move layer preparation to bounded blocking workers (#336)
- Detect guest control readiness sooner (#342)
- Write layer images directly to staged files (#335)
- Reuse downloaded artifact buffers (#338)
- Observe startup readiness every 50 ms (#331)
- Reduce executable layer packing cost (#330)

### Refactoring

- **proxy:** Allow listener ownership handoff (#328)
- **proxy:** Drain accepted HTTP connections (#323)
- **cron:** Inject the scheduled command executor (#324)

## [2026.11.7] - 2026-11-11

### Fixes

- **logs:** Preserve tenant line endings (#321)

## [2026.11.6] - 2026-11-10

### Features

- **vm:** Verify snapshot memory with fs-verity (#319)
- **storage:** Seal and measure fs-verity files (#315)
- **storage:** Enable verity on new ext4 host filesystems (#314)

### Fixes

- **vm:** Recover from hypervisor runtime failures (#318)
- **vm:** Preserve restart budgets when replacing snapshots (#317)

## [2026.11.5] - 2026-11-09

### Features

- **metrics:** Expose snapshot restore phase histograms (#311)
- **exports:** Select output format per export (#309)
- **exports:** Publish prepared directories locally (#307)

### Fixes

- **init:** Wait for guest control socket readiness (#310)
- **exports:** Preserve guest symlinks in bundles (#306)

## [2026.11.4] - 2026-11-08

### Features

- **api:** Tunnel deployment-scoped guest connections (#304)
- **config:** Configure a private guest service socket (#302)
- **guest:** Open deployment-fenced service connections (#301)

### Fixes

- **guest:** Backport the ext4 NULL folio correction (#298)

### Refactoring

- **ipc:** Share private host socket binding (#303)
- **state:** Share guest activity leases beyond cron (#299)

## [2026.11.3] - 2026-11-06

### Fixes

- **install:** Check storage in the host mount namespace (#296)

## [2026.11.2] - 2026-11-06

### Fixes

- **ci:** Stabilize integration checks (#294)
- **install:** Initialize signature-free host storage (#292)

## [2026.11.1] - 2026-11-04

### Features

- Report host CPU vulnerability status at startup (#286)
- **proxy:** Redirect the configured fallback hostname (#289)
- Reject hosts with active kernel samepage merging (#285)
- **Breaking:** Require host SMT to be disabled (#284)
- Publish structured tenant log records (#263)
- Report deployment cron registrations (#262)
- Initialize and mount configured host storage (#280)
- Include guest usage measurements in host reports (#261)

### Fixes

- **ci:** Elevate only integration test executables (#288)
- Reject snapshots from outdated guest images (#287)
- **start:** Bind applied inputs to service activations (#282)
- **start:** Persist unapplied service changes across invocations (#279)
- **install:** Allow default AWS credential providers (#274)

### Refactoring

- **config:** Name the fallback hostname origin_host (#290)

### Documentation

- Document host requirements for workload isolation (#283)

## [2026.11.0] - 2026-11-02

### Fixes

- **guest:** Update kernel and Debian base image (#272)

## [2026.10.7] - 2026-10-28

### Features

- Support configured JWKS URLs for JWT access policies (#258)
- **Breaking:** Configure per-app JWT access policies (#257)
- Verify JWT policies in the HTTP proxy (#255)

### Documentation

- Document Cloudflare Access setup (#259)

## [2026.10.6] - 2026-10-27

### Fixes

- Prevent external access to internal HTTP ports (#254)

## [2026.10.5] - 2026-10-22

### Fixes

- Mount devpts and send upgrade requests in origin form (#252)

## [2026.10.4] - 2026-10-14

### Fixes

- Forget reports for removed exports (#248)

### Maintenance

- Deploy docs on each release (#249)

## [2026.10.3] - 2026-10-07

### Features

- Derive VM CPU and memory limits from guest resources (#244)
- Bound concurrent VM boots and restores (#243)
- Bound HTTP concurrency across the host and per app (#242)
- Keep bounded HTTP request logs for each app (#239)

### Fixes

- Reserve VM memory for snapshots (#246)
- Report a start refused for want of a slot on a record, not only in a log (#241)
- Preserve USTAR paths when assembling OCI layers (#238)
- Synchronize guest clocks before resuming restored tenants (#237)

### Maintenance

- Cover popular remote OCI image unpacking in CI (#240)

## [2026.10.2] - 2026-10-04

### Features

- Pull digest-pinned images from public OCI registries (#234)
- Prepare OCI image layers on the host (#218)
- Assemble OCI image archives (#217)

### Documentation

- Consolidate OCI image guidance in layers (#235)

## [2026.10.1] - 2026-10-04

### Features

- Require the Firecracker jailer for every microVM (#232)
- Isolate VMM children in private mount namespaces (#227)
- Stage trusted VM inputs for jail rebuilding (#226)
- Reserve stable non-root identities during installation (#224)
- Readopt VMMs from their recorded root and identity (#222)
- Assign persistent TAPs to non-root VMMs (#220)
- **exports:** Include the app crontab in export bundles (#216)

### Fixes

- Verify and atomically publish microVM snapshots (#212)
- Publish snapshots through a private exchange (#228)
- Verify recorded VMM peers before API commands (#223)
- Reach guest services through their VMM directory (#219)
- Protect private guest sockets from path replacement (#214)
- Persist host identity from accepted desired state (#209)

### Refactoring

- Share guest channel attachment across boot and readoption (#225)
- Separate VMM command construction from supervision (#221)

### Documentation

- Explain automatic jailer isolation in host setup (#230)

### Maintenance

- Prove jailed VMM isolation across sleep and readoption (#229)
- Embed the matching Firecracker jailer (#211)

## [2026.10.0] - 2026-10-03

### Features

- Schedule and cancel cron jobs on the host (#202)
- Dispatch guest cron commands and collect their output (#201)
- Drain cron runs before stopping their deployment (#203)
- Track due cron jobs and keep active guests awake (#200)
- Receive crontabs from current guest deployments (#199)
- Execute cron commands inside the guest (#198)
- Persist deployment-scoped cron registrations (#197)
- Parse crontabs in the configured host time zone (#196)
- Define the guest cron execution transport (#195)
- Register guest cron jobs with crontab (#194)
- Define crontab registration and host policy (#192)

### Fixes

- Recheck sleep eligibility under the transition lock (#191)
- Release activator pools when their apps are removed (#189)

### Documentation

- Explain guest crontabs and host scheduling policy (#205)

### Maintenance

- Require fresh cron registration after deployment replacement (#207)
- Cover cron execution and scheduled guest lifecycle (#204)
- Remove CLAUDE.md symlink and clarify PR guidance (#193)
- Cancel superseded pull request runs (#190)
- Bound the drain of an expired app lifetime (#188)
- Keep an app awake while a quiet request is open (#183)
- Run the new artifact when replacing a sleeping deployment (#186)
- The ports an app names besides its HTTP one (#150)
- Isolate the new owner of a reused slot (#185)
- A tenant's output, its restarts and its silence (#149)
- Recover a killed microVM without disturbing its neighbour (#187)
- Isolation asked of the kernel rather than of the ruleset's text (#148)
- Concurrent callers restore one guest and all receive answers (#182)
- A volume belongs to one app and keeps what that app put in it (#147)
- Sleep and wake, from the caller's side (#146)
- What the document names, what it stops naming, and what the report claims (#143)
- A lane that boots real microVMs, and the tenant it boots (#141)

## [2026.9.1] - 2026-09-30

### Fixes

- Require complete braced environment references (#180)

## [2026.9.0] - 2026-09-29

Initial release.
