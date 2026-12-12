# Enumeray 2 feature catalogue

The baseline has **37 capabilities**. Each row owns an observable requirement and points to its detailed contract and acceptance test. IDs are permanent. Change status only with reviewable evidence for the paired revisions. A passing example alone does not qualify a feature.

| Status | Evidence required |
| --- | --- |
| Proposed | Open decision with a named use case. |
| Specified | Normative contract and observable acceptance criteria exist. This is the design baseline for review. |
| Implemented | Product entry points exist with linked implementation and focused tests. |
| Verified | All acceptance cases pass on the identified client/service pair and required execution hosts. Link the evidence. |
| Deferred | Outside the current delivery with an explicit reason. |
| Retired | Removed from the supported surface with a recorded replacement or rationale. |

## Identity and sharing

| ID | Capability and specification | Acceptance | Status |
| --- | --- | --- | --- |
| ID-01 | [Authenticate a user](interfaces/configuration.md) | [Case](verification/acceptance.md#id-01) | Specified |
| SH-01 | [Reserve and resume a private share](behaviour/sharing.md) | [Case](verification/acceptance.md#sh-01) | Specified |
| SH-02 | [Stage an immutable version](interfaces/publication.md) | [Case](verification/acceptance.md#sh-02) | Specified |
| SH-03 | [Check a candidate before activation](interfaces/publication.md#smoke-trial) | [Case](verification/acceptance.md#sh-03) | Specified |
| SH-04 | [Activate conditionally and pin work](behaviour/sharing.md#activation-and-availability) | [Case](verification/acceptance.md#sh-04) | Specified |
| AC-01 | [Invite a verified recipient](behaviour/access.md) | [Case](verification/acceptance.md#ac-01) | Specified |
| AC-02 | [List, rotate and revoke access](behaviour/access.md#revocation-boundary) | [Case](verification/acceptance.md#ac-02) | Specified |
| AC-03 | [Enforce object-level privacy](interfaces/api.md#principals-and-scopes) | [Case](verification/acceptance.md#ac-03) | Specified |
| AC-04 | [List accessible shares](interfaces/cli.md#shares) | [Case](verification/acceptance.md#ac-04) | Specified |

## Recipient and workspace

| ID | Capability and specification | Acceptance | Status |
| --- | --- | --- | --- |
| CL-01 | [Inspect and initialize](interfaces/cli.md#init) | [Case](verification/acceptance.md#cl-01) | Specified |
| CL-02 | [Select a workspace and resolve aliases](interfaces/workspace.md#identity) | [Case](verification/acceptance.md#cl-02) | Specified |
| CL-03 | [Apply effective parameters](interfaces/inputs-outputs.md#effective-values) | [Case](verification/acceptance.md#cl-03) | Specified |
| CL-04 | [Submit and collect in one command](interfaces/cli.md#submit) | [Case](verification/acceptance.md#cl-04) | Specified |
| CL-05 | [Report status and structured output](interfaces/cli.md#automation) | [Case](verification/acceptance.md#cl-05) | Specified |
| CL-06 | [Resume an ambiguous submission](behaviour/recovery.md) | [Case](verification/acceptance.md#cl-06) | Specified |
| CL-07 | [Validate inputs before submitting](interfaces/cli.md#validate-inputs-before-submitting) | [Case](verification/acceptance.md#cl-07) | Specified |
| CL-08 | [Recover a result from another machine](interfaces/cli.md#collect-by-service-run-id) | [Case](verification/acceptance.md#cl-08) | Specified |

## Execution and recovery

| ID | Capability and specification | Acceptance | Status |
| --- | --- | --- | --- |
| WK-01 | [Admit through an outbound lease](behaviour/workers.md) | [Case](verification/acceptance.md#wk-01) | Specified |
| WK-02 | [Recover an assignment](behaviour/workers.md#session-protocol) | [Case](verification/acceptance.md#wk-02) | Specified |
| WK-03 | [Finish accepted runs before shutdown](behaviour/workers.md#draining-on-shutdown) | [Case](verification/acceptance.md#wk-03) | Specified |
| EX-01 | [Invoke a local program](interfaces/execution.md#invocation) | [Case](verification/acceptance.md#ex-01) | Specified |
| EX-02 | [Resolve the requested runtime](interfaces/execution.md#python-resolution) | [Case](verification/acceptance.md#ex-02) | Specified |
| EX-03 | [Supervise interrupted local work](interfaces/execution.md#local-execution) | [Case](verification/acceptance.md#ex-03) | Specified |
| EX-04 | [Track external work through hooks](interfaces/execution.md#external-execution) | [Case](verification/acceptance.md#ex-04) | Specified |
| EX-05 | [Qualify external execution in a real environment](interfaces/execution.md#external-execution) | [Case](verification/acceptance.md#ex-05) | Specified |
| RN-01 | [Admit atomically and replay](behaviour/runs.md#admission) | [Case](verification/acceptance.md#rn-01) | Specified |
| RN-02 | [Cancel durably](behaviour/runs.md#cancellation) | [Case](verification/acceptance.md#rn-02) | Specified |
| RN-03 | [Distinguish outcome and delivery](behaviour/runs.md#delivery) | [Case](verification/acceptance.md#rn-03) | Specified |
| RN-04 | [Limit waiting runs per share](behaviour/runs.md#waiting-run-limit) | [Case](verification/acceptance.md#rn-04) | Specified |
| LG-01 | [Reconnect logs and report truncation](behaviour/logging.md) | [Case](verification/acceptance.md#lg-01) | Specified |

## Files and protocol

| ID | Capability and specification | Acceptance | Status |
| --- | --- | --- | --- |
| IO-01 | [Validate portable paths](interfaces/inputs-outputs.md#paths) | [Case](verification/acceptance.md#io-01) | Specified |
| IO-02 | [Preserve complete directory trees](behaviour/transfers.md#freeze-before-sending) | [Case](verification/acceptance.md#io-02) | Specified |
| IO-03 | [Resume verified multipart uploads](interfaces/api.md#transfer-protocol) | [Case](verification/acceptance.md#io-03) | Specified |
| IO-04 | [Verify downloads and exports](behaviour/transfers.md#download-collect-and-export) | [Case](verification/acceptance.md#io-04) | Specified |
| IO-05 | [Retain partial outputs safely](interfaces/inputs-outputs.md#inventory-and-finalization) | [Case](verification/acceptance.md#io-05) | Specified |
| IO-06 | [Expire and reclaim safely](behaviour/retention.md) | [Case](verification/acceptance.md#io-06) | Specified |
| AP-01 | [Conform to the HTTP contract](interfaces/api.md) | [Case](verification/acceptance.md#ap-01) | Specified |

## Scope boundary

The [scope statement](product/vision.md#first-delivery) records excluded workflows. Introducing a new command, managed worker class, user role, data format or external dependency requires an amended journey and a feature with its own acceptance case. A separate public catalogue, pre-enrolled connector, grant administration for compute sites and standalone file commands have no place in this baseline.
