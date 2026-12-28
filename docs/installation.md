# Installation

Install the collector on Kubernetes with its Helm chart. By default, the chart runs three workloads: the OOB collector, NICo hardware health, and a telemetry gateway that forwards NICo's metrics and logs to Fleet Intelligence.

For DEB/RPM installations, use the [Linux package guide](host-installation.md).

For a NICo-managed site, use [target source configuration](configuration.md#target-source) to configure the target source and mount its OAuth2 client credential files.

## Prerequisites

- A Kubernetes cluster you can reach with `kubectl`
- Helm 3 or 4
- Network access from the cluster to your BMCs and to Fleet Intelligence
- The IP and MAC address of each BMC, and its login credentials
- A [service key](credentials.md#get-a-service-key) for Fleet Intelligence with the **Enroll Machines** scope

## Choose a chart version

Choose a version from the [NGC chart listing](https://catalog.ngc.nvidia.com/orgs/nvidia/teams/fleet-intelligence/helm-charts/fleet-intelligence-oob-collector) and open the matching version of the [published collector documentation](https://docs.nvidia.com/fleet-intel/oob-collector) before creating any Secrets. Continue with that version's guide so the Secret names and keys match your chart. For example, for chart `1.0.0`, read `docs/installation.md` at the `v1.0.0` Git tag.

Set the chart version in the shell where you'll run Helm. Replace `<chart-version>` with the version you chose, using the chart's spelling without a leading `v`.

```bash
export OOB_CHART_VERSION='<chart-version>'
```

## Set up your shell

List your Kubernetes contexts, then replace `your-cluster-context` with the one for this installation.

```bash
kubectl config get-contexts
kubectl config use-context 'your-cluster-context' && kubectl config current-context
```

Confirm that the last command printed the intended context before creating the namespace or Secrets. `kubectl` and `helm` use the current context, so keep it selected until you finish.

```bash
export NAMESPACE=fleet-intelligence
kubectl create namespace "$NAMESPACE"
```

If the namespace already exists, `kubectl` reports `AlreadyExists`. Create a private working directory. The `chmod` command also protects the directory if it already exists.

```bash
mkdir -m 700 -p ~/fleetint-oob && chmod 700 ~/fleetint-oob && cd ~/fleetint-oob
```

Confirm you are in `~/fleetint-oob` before saving files. The examples use filenames relative to this directory. If you open a new terminal, confirm the context and set `OOB_CHART_VERSION` and `NAMESPACE` again, then run the working directory commands.

## Create the Secrets

The collector reads BMC logins from a credentials file and authenticates with the service key. Both go into Kubernetes Secrets; the chart only references them. To sync the Secrets from Vault or OpenBao instead, follow [Credentials](credentials.md) and continue at [Save your values file](#save-your-values-file).

Prepare a private credentials file:

```bash
(umask 077; touch credentials.json) && chmod 600 credentials.json
```

Save this JSON in `credentials.json` and replace the example username and password:

```json
{
  "profiles": {
    "compute": {
      "username": "replace-with-bmc-username",
      "password": "replace-with-bmc-password"
    }
  }
}
```

This is a complete file for compute BMCs that share one login. Each target in your values file selects a profile by name, here `compute`. Add more only if you need them:

- **Another profile:** if other BMCs, such as NVSwitch trays, use a different login, add a profile such as `nvswitch` next to `compute` and select it on those targets. Profiles no target uses are allowed, but leave out ones you don't need.
- **A per-MAC override:** if a single BMC has its own username or password, add an [override for its MAC](configuration.md#how-credentials-are-resolved).

Create the credentials Secret, then paste the service key when prompted. The key isn't echoed or saved to disk.

```bash
kubectl -n "$NAMESPACE" create secret generic fleet-intelligence-bmc-credentials \
  --from-file=credentials.json

printf 'Service key: '; read -rs SERVICE_KEY; echo
printf '%s' "$SERVICE_KEY" | kubectl -n "$NAMESPACE" create secret generic \
  fleet-intelligence-service-key --from-file=service-key=/dev/stdin
unset SERVICE_KEY
```

If a Secret already exists, `kubectl` reports `AlreadyExists`. To replace its contents, follow [Update credentials](#update-credentials).

## Save your values file

Save this as `values.yaml`, replace the example values, and add one entry under `targets` for each BMC:

```yaml
inventory:
  computeZone: your-compute-zone  # Optional. Exact compute zone name in Fleet Intelligence.
  nodeGroup: your-node-group      # Optional. Exact node group name in Fleet Intelligence.
  targets:
    - kind: compute               # Optional. compute, nvswitch, power_shelf, or unknown (default).
      name: your-node-name        # Optional. Display name; can't be blank.
      bmc:
        ip: 192.0.2.10              # Required. BMC IP address, without a scheme or port.
        mac: "00:11:22:33:44:55"    # Required. BMC MAC address, in quotes; unique per target.
        credentialsProfile: compute # Profile name in credentials.json.
backend:
  serviceKey:
    existingSecret: fleet-intelligence-service-key
    secretKey: service-key
```

Replace every `your-...` value and the example address and MAC. Delete an optional line to leave it unset.

The `backend.serviceKey` reference points to the service key Secret created in this guide. The chart uses the default BMC credentials Secret and production Fleet Intelligence endpoint. Add `port` to a target only if its Redfish port isn't `443`. [Configuration](configuration.md#targets) lists every field, including per-target placement and labels.

## Install

```bash
helm upgrade --install fleet-intelligence-oob-collector \
  fleet-intelligence-oob-collector \
  --repo https://helm.ngc.nvidia.com/nvidia/fleet-intelligence \
  --version "$OOB_CHART_VERSION" \
  --namespace "$NAMESPACE" \
  --values values.yaml
```

Helm returns once it has applied the release; the pods start in the next step. If you pull images through a private registry mirror, set `imagePullSecrets` and authenticate Helm to the chart registry as your organization requires. Collector and NICo image tags default to the chart version; see [workload settings](configuration.md#workload-settings).

## Verify

1. Watch the pods start. Image pulls can take a few minutes.

   ```bash
   kubectl -n "$NAMESPACE" get pods -w \
     -l app.kubernetes.io/instance=fleet-intelligence-oob-collector
   ```

   With the default components, three pods start. NICo first shows `Init:0/1` and `PodInitializing` while it generates its configuration. When all three look like this, press Ctrl+C:

   ```text
   NAME                                                            READY   STATUS    RESTARTS   AGE
   fleet-intelligence-oob-collector-6c9f7d8b5-k2x9p                1/1     Running   0          3m
   fleet-intelligence-oob-collector-otel-gateway-5d8f6c7b9-r4t7w   1/1     Running   0          3m
   nico-hardware-health-7f9b6d4c8-m3n5q                            1/1     Running   0          3m
   ```

   Pod name suffixes differ in your cluster. If you disabled a component, its pod doesn't appear. If a pod shows any other status or keeps restarting, see [Troubleshoot](#troubleshoot).

2. Follow the collector log to check enrollment and the first inventory upload. Skip this check if you disabled the collector.

   ```bash
   kubectl -n "$NAMESPACE" logs --follow deployment/fleet-intelligence-oob-collector
   ```

   Look for `backend enrollment succeeded` and `first inventory upload accepted in this cycle`. The first upload can take several minutes, depending on the number of BMCs, their response times, and whether collection needs a retry. If you see warnings or errors while you wait, use [Troubleshoot](#troubleshoot) to decide what to check. Press Ctrl+C once you've seen the first upload or identified a failure.

3. If you enabled the collector, find each BMC's MAC under Machines in Fleet Intelligence and check that its inventory shows the expected hardware.

4. If you enabled NICo, verify telemetry delivery. Look for recent BMC sensor readings for the configured machines and confirm that expected BMC log events arrive. Check in Fleet Intelligence when using the bundled gateway, or at your configured OTLP destination when using an external collector.

   If telemetry is missing, check NICo and the bundled gateway logs. Skip the second command if you disabled the gateway.

   ```bash
   kubectl -n "$NAMESPACE" logs deployment/nico-hardware-health
   kubectl -n "$NAMESPACE" logs deployment/fleet-intelligence-oob-collector-otel-gateway
   ```

   Empty logs can be normal for NICo's `generate-nico-config` init container and the gateway. Use recent telemetry at the destination to confirm delivery.

## Troubleshoot

Find the pod's status in the output of the watch command:

| Pod status | What to check |
| --- | --- |
| `Pending` | The pod's events, for insufficient resources or scheduling settings that match no node. See [workload settings](configuration.md#workload-settings). |
| `ErrImagePull` or `ImagePullBackOff` | That the nodes can reach `nvcr.io` or your registry mirror, and that `imagePullSecrets` is set for a mirror. |
| `CreateContainerConfigError`, or a `FailedMount` event | That the Secrets referenced by the chart exist in `$NAMESPACE` and contain the configured keys. See [Fleet Intelligence connection](configuration.md#fleet-intelligence-connection) for the service key reference. |
| `Init:Error` or `Init:CrashLoopBackOff` on `nico-hardware-health` | The logs of its `generate-nico-config` init container. |
| `CrashLoopBackOff` | The logs of the previous, crashed container (`--previous`). |
| `Running` but not ready | The container's logs. |

These commands show a pod's events and logs. Set `POD` to the name from the watch output. Set `CONTAINER` to `collector`, `nico-hardware-health`, `otel-gateway`, or `generate-nico-config` for the NICo init container.

```bash
POD='your-pod-name'
CONTAINER='collector'
kubectl -n "$NAMESPACE" describe pod "$POD"
kubectl -n "$NAMESPACE" logs "$POD" --container "$CONTAINER"
kubectl -n "$NAMESPACE" logs "$POD" --container "$CONTAINER" --previous
```

If startup stalls, use the affected Deployment's name to check its conditions.

```bash
DEPLOYMENT='your-deployment-name'
kubectl -n "$NAMESPACE" describe deployment "$DEPLOYMENT"
```

If the Deployment reports `ProgressDeadlineExceeded`, Kubernetes detected that the rollout stopped making progress. Use the pod events and logs to identify the cause.

If the pods run but collection fails, check the collector log. Per-BMC problems are logged at `warn` with `bmc_mac`, `bmc_address`, and the reason. Set the collector log level to `debug` to also see healthy per-BMC results.

| Log message or symptom | What it means and what to check |
| --- | --- |
| Enrollment fails with HTTP `401` or `403` | Fleet Intelligence refused the enrollment request. The affected workload exits and Kubernetes retries startup. Check that the service key is valid, has the **Enroll Machines** scope, and belongs to the intended organization. Check `backend.url` as well. |
| `retrying failed inventory targets after a delay` | The collector will retry the affected BMCs once after about five minutes. Check earlier warnings for the affected MAC and the cause. If Redfish rejected the login, check the target's `bmc.credentialsProfile`, its MAC override, and the BMC account. |
| `backend JWT rejected; enrolling again before retry` | An inventory upload received HTTP `401`. The collector re-enrolls and retries the upload once. If that fails, check the service key and backend URL. |
| `backend rejected inventory node` or `inventory mini-batch export failed` | The backend rejected a node or the batch could not be uploaded. The collector continues with later batches when possible. Check the logged reason and MAC for a node rejection, or the error and backend connectivity for a batch failure. |
| NICo logs `failed to connect to otlp target` with `Name does not resolve` | NICo could not resolve the OTLP endpoint hostname. See [NICo cannot resolve the telemetry gateway](#nico-cannot-resolve-the-telemetry-gateway). |
| The gateway reports repeated telemetry export errors | Inspect the HTTP status or connection error in the gateway log. Check backend connectivity and certificate trust from the cluster. For HTTP `401`, the gateway attempts to re-enroll and replay the request once when it can. If enrollment fails, check the service key and backend URL. |
| A BMC can't be read, or its inventory is missing or wrong, and the log doesn't say why | [Collect diagnostics for the BMC](#collect-diagnostics-for-a-bmc). |
| Fleet Intelligence or the collector log reports an attestation evidence collection error | [Check attestation evidence collection](#check-attestation-evidence-collection). |

If `helm upgrade --install` itself fails, render the chart locally to see download, values validation, or template errors:

```bash
helm template fleet-intelligence-oob-collector fleet-intelligence-oob-collector \
  --repo https://helm.ngc.nvidia.com/nvidia/fleet-intelligence \
  --version "$OOB_CHART_VERSION" --namespace "$NAMESPACE" \
  --values values.yaml --debug
```

### NICo cannot resolve the telemetry gateway

NICo repeatedly logs `failed to connect to otlp target` with `Name does not resolve`. New hardware metrics and logs stop arriving at the configured destination, even though the NICo pod can still show `Running`.

Check the gateway hostname in the warning. A short Kubernetes Service name depends on the NICo pod's DNS search list.

With the bundled gateway, compare the hostname in the warning with the gateway Service name, the release namespace, and the cluster's DNS domain. You can identify the domain from the NICo pod's `<namespace>.svc.<cluster-domain>` DNS search entry. If the chart's [`clusterDomain` setting](configuration.md#components-and-telemetry) differs, update it in `values.yaml` and [upgrade the Helm release](#update-an-installation).

When you run [your own OTLP/gRPC collector](configuration.md#components-and-telemetry) as a Kubernetes Service, set `telemetry.endpoint` to its full Service DNS name. Use your collector's Service name, namespace, cluster domain, and port. The trailing dot after the cluster domain makes the hostname absolute, so NICo can resolve it without using the search list.

```yaml
otelGateway:
  enabled: false
telemetry:
  endpoint: "http://otel-collector.observability.svc.cluster.local.:4317"
```

For a collector outside the cluster, use its reachable OTLP/gRPC URL.

### Collect diagnostics for a BMC

The `diagnose` command reads a BMC once, the way the collector does, and prints a JSON report with the inventory the collector would upload and every Redfish request it sent: the path, the time it took, the outcome, any error, the HTTP status of an error response, and the response body when the collector has it. The report starts with the time it was made and the collector version. It uploads nothing. The report shows only this one read. The running collector reads the BMC again every cycle, so a temporary failure in the report can be absent from what the collector uploads. Use the report to find out why a BMC can't be read or why its inventory is missing or wrong.

The command below uses the config and BMC access already available in the collector pod. For a Linux machine with access to the BMC, see [standalone diagnostics setup](host-configuration.md#run-diagnostics-from-a-standalone-linux-host).

Set `BMC_MAC` to the BMC's MAC address, then run the command in the collector pod. It saves the report in your working directory as a new file named with the current UTC time, such as `diagnostics-20261207T153000Z.json`, `umask 077` makes the file readable only by you, and `set -C` stops the command if a file with that name already exists:

```bash
BMC_MAC='00:11:22:33:44:55'
(umask 077; set -C; kubectl -n "$NAMESPACE" exec deployment/fleet-intelligence-oob-collector --container collector -- \
  /bmc-collector diagnose --config /etc/fleet-intelligence/config.toml \
  --insecure-tls --bmc-mac "$BMC_MAC" > "diagnostics-$(date -u +%Y%m%dT%H%M%SZ).json")
```

Remove `--insecure-tls` if you set `bmcCollector.redfish.insecureTls` to `false`, and add `--disable-latency-probe` if you set `bmcCollector.latencyProbe.enabled` to `false`. To read more BMCs, repeat `--bmc-mac`; the command reads them one at a time and, unless you set `bmcCollector.logLevel` above `info`, shows a log line in your terminal when it starts and finishes each one, while the report goes to the file. It uses the default request limits and timeout of [collection settings](configuration.md#collection-settings). If you changed them, pass the matching options: `--bmc-max-in-flight` for `maxInFlight`, `--timeout-seconds` for `timeoutSeconds`, and both `--bmc-requests-per-second` and `--bmc-burst` set to your `requestsPerSecond` value, because the chart uses that value for both. To see the defaults, run `kubectl -n "$NAMESPACE" exec deployment/fleet-intelligence-oob-collector --container collector -- /bmc-collector diagnose --help`. Its requests come on top of those of the running collector.

The collector cleans the report on a best-effort basis before it prints it:

- It hides the values of properties whose names suggest credentials, such as passwords, tokens, keys, cookies, and sessions.
- It hides IP addresses, and the values of properties that hold addresses or host names, such as `Address`, `HostName`, and `NameServers`.
- It removes the scheme, user information, host, and port of each URL, and hides query values except for parameters whose names start with `$`, such as the Redfish query option `$expand`. URLs inside error messages read `[URL_REDACTED]`.

Hidden values read `[REDACTED]`. An error response body that isn't JSON, such as a proxy's HTML error page, or that is over 1 MiB, is kept as text. The same URL, query value, and IP address rules apply to text bodies, so passwords and other sensitive details can still appear in the text. Read those bodies before you share the report. The report keeps hardware identifiers, such as serial numbers and MAC addresses, which the collector already uploads to Fleet Intelligence. The cleaning can miss a credential or a detail of your site, for example a host name in a description or a value quoted in an error message. Review the whole report before you share it, and remove anything you don't want to share.

To limit memory use, the report keeps at most 10,000 requests and 64 MiB of response bodies, measured as compact JSON, for the whole run. `requestsLeftOut` and `bodiesLeftOut` count what it leaves out past these limits. Error messages are cut at about 4 KiB and error response bodies at about 1 MiB. A successful response that isn't JSON is listed with its decode error but without its body.

### Check attestation evidence collection

Run `diagnose --attestation` for an affected BMC when Fleet Intelligence or the collector log reports an evidence collection error. The check uses the collector's BMC connection settings and generates a local nonce. It requests signed measurements from each GPU integrated root of trust (IRoT) that advertises the signed-measurement action. The request can start a BMC task, so run the check between scheduled attestation attempts for the same BMC.

Set `BMC_MAC` to the affected BMC's MAC address and use the same TLS, timeout, and request limits as the collector. See [Collect diagnostics for a BMC](#collect-diagnostics-for-a-bmc) for the matching options. At the default `info` level, stderr shows progress through BMC Redfish access and `ComponentIntegrity` discovery. For each eligible GPU IRoT, it shows the measurement request, any wait for a measurement task, the signed-measurement and certificate-chain reads, and the collection result. The command writes the final JSON report to stdout, and the example saves it to a private file.

```bash
BMC_MAC='00:11:22:33:44:55'
(umask 077; set -C; kubectl -n "$NAMESPACE" exec deployment/fleet-intelligence-oob-collector --container collector -- \
  /bmc-collector diagnose --config /etc/fleet-intelligence/config.toml \
  --insecure-tls --bmc-mac "$BMC_MAC" --attestation > "attestation-diagnostics-$(date -u +%Y%m%dT%H%M%SZ).json")
```

Exit code `0` means the command wrote the JSON report, even if every BMC has `success: false`. In scripts, check `success`, `collectedComponents`, and `failedComponents` for each BMC. `checksLeftOut` counts entries omitted from that BMC's `checks` list.

The report shows each step's outcome, elapsed time, and HTTP status when available. For Redfish requests, use `method` and the sanitized `path` to confirm the endpoint the collector attempted. A path ending in `%3F[REDACTED]` or `%23[REDACTED]` shows that the request path contained an encoded `?` or `#` and that the rest of the path was masked.

If a `GET` for a `ComponentIntegrity` member fails, the command records the failure and checks the remaining members. `failedMemberReads` counts these failures. Any member read failure sets that BMC's `success` to `false`.

After a signed-measurement request returns HTTP `202`, diagnostics polls a usable task URI from the response body. If the body is empty or has no usable URI, diagnostics follows a valid `Location` header. It treats HTTP `202` and a task resource without `TaskState` as pending. A final successful action response indicates completion. An incomplete or invalid monitor response fails the check for that GPU. After completion, diagnostics reads the measurement action's `/data` endpoint and the certificate chain. If neither reference is usable, the report records `missingTaskReference` and the check moves to the next GPU to avoid reading older measurements from `/data`.

`taskReferencePresent` reports whether the body had a usable task URI, so it can be `false` when diagnostics follows the monitor. `locationPresent` reports whether the `Location` header was present. Scheduled collection follows the body task URI when present and otherwise reads `/data` directly. Diagnostics keeps polling an `Interrupted` task, which Redfish expects to restart. Scheduled collection treats that state as a failure. If a diagnostic task poll reaches the deadline, the report keeps the poll's method and path and any HTTP status already received.

For a Redfish error, check `redfishErrorCode` and `redfishMessageIds` for available registry codes. If `GET /redfish/v1/Chassis/<component-id>/Certificates/CertChain` returns HTTP `403`, check the BMC account's certificate access and any proxy authorization. Fleet Intelligence verification and upload are outside this check. Review the report before sharing it with support.

## Update an installation

Run these steps from `~/fleetint-oob` with the release's context and namespace selected, as in [Set up your shell](#set-up-your-shell).

### Update credentials

For Secrets synced from Vault or OpenBao, change the value at the source and let the operator sync it. For Secrets you manage by hand, use these commands to update the configured keys in place. Server-side apply with the field manager below avoids writing the updated values to a last-applied annotation.

To change BMC logins, edit `credentials.json`, then run:

```bash
kubectl -n "$NAMESPACE" create secret generic fleet-intelligence-bmc-credentials \
  --from-file=credentials.json --dry-run=client -o yaml |
  kubectl -n "$NAMESPACE" apply --server-side --force-conflicts \
    --field-manager=fleetint-oob-install -f -
```

To replace the service key, use the Secret name and data key your release already uses. The example below matches the values file in this guide. See [Fleet Intelligence connection](configuration.md#fleet-intelligence-connection) for the chart defaults.

```bash
SECRET='fleet-intelligence-service-key'
SECRET_KEY='service-key'
printf 'Service key: '; read -rs SERVICE_KEY; echo
printf '%s' "$SERVICE_KEY" | kubectl -n "$NAMESPACE" create secret generic \
  "$SECRET" --from-file="$SECRET_KEY=/dev/stdin" \
  --dry-run=client -o yaml |
  kubectl -n "$NAMESPACE" apply --server-side --force-conflicts \
    --field-manager=fleetint-oob-install -f -
unset SERVICE_KEY
```

If you previously managed either Secret using client-side `kubectl apply`, its `last-applied-configuration` annotation can still contain credential data. After a successful update, remove that annotation from each affected manually managed Secret. Set `SECRET` to its name. This command reports the Secret name without displaying the annotation.

```bash
SECRET='fleet-intelligence-service-key'
kubectl -n "$NAMESPACE" annotate secret "$SECRET" kubectl.kubernetes.io/last-applied-configuration-
```

Follow [Rotation and ownership](credentials.md#rotation-and-ownership) for reload timing and restart commands.

### Add BMCs or change settings

Add the new entries under `inventory.targets` in `values.yaml`, keeping the BMCs you still collect. If a new BMC needs a new login, [update the credentials](#update-credentials) first. Run the [install command](#install) again with the [installed chart version](#upgrade-the-chart), then [verify the rollout](#verify-an-update). Target changes restart the collector and NICo.

### Upgrade the chart

Check the installed version:

```bash
helm list -n "$NAMESPACE" --filter '^fleet-intelligence-oob-collector$'
```

Read the [OOB Collector documentation](https://docs.nvidia.com/fleet-intel/oob-collector) for the new chart version and confirm that the chart points to the Secret containing your service key. See [Fleet Intelligence connection](configuration.md#fleet-intelligence-connection) for the default Secret name and key.

Set `OOB_CHART_VERSION` to the new chart version and run the [install command](#install) again. Then [verify the rollout](#verify-an-update).

### Verify an update

After Helm returns, follow the latest rollout of each Deployment in the release. This reports progress while Kubernetes starts the updated pods.

```bash
kubectl -n "$NAMESPACE" rollout status deployment \
  -l app.kubernetes.io/instance=fleet-intelligence-oob-collector --timeout=10m
```

When the rollouts complete, repeat [Verify](#verify) for the affected workloads and targets. If a rollout stalls, see [Troubleshoot](#troubleshoot).

## Disconnect an individual machine

Before you delete a machine in Fleet Intelligence (the Delete Machine flow), remove it from every collector that monitors it. Otherwise the next collection cycle reports it again. Data that was already uploaded stays in Fleet Intelligence.

If your values file is generated by configuration management, make the change there too, so the machine doesn't come back on the next deploy. Substitute your own resource names in the commands below.

1. In your values file, find the target with the machine's BMC `bmc.mac` under `inventory.targets` and delete it. If it's the last target, [uninstall the collector](#uninstall-the-oob-collector) instead, because the target list can't be empty.
2. Run the same `helm upgrade --install` command with the updated file. The collector and NICo restart with the new target list.
3. Wait for both to finish restarting:

   ```bash
   kubectl -n "$NAMESPACE" rollout status deployment/fleet-intelligence-oob-collector --timeout=10m
   kubectl -n "$NAMESPACE" rollout status deployment/nico-hardware-health --timeout=10m
   ```

Skip the NICo command if NICo is disabled. Then confirm that the release's ConfigMap no longer contains the machine's MAC, and check the [collector logs](#verify) to make sure the remaining targets still work. A few uploads that were already in progress may still arrive after the restart.

Keep the shared credentials Secret. If the machine had its own MAC override in the credentials file, you can remove it once nothing else uses it.

## Uninstall the OOB collector

Uninstalling stops collection for every target in the release. Data that was already uploaded stays in Fleet Intelligence. Substitute your own release name if it differs, and turn off any automation that would reinstall the release.

1. Remove the Helm release, including its OOB collector, NICo hardware health, and OpenTelemetry gateway:

   ```bash
   helm uninstall fleet-intelligence-oob-collector -n "$NAMESPACE" --wait --timeout 10m
   ```

2. Verify that no pods remain for the release:

   ```bash
   kubectl -n "$NAMESPACE" get pods -l app.kubernetes.io/instance=fleet-intelligence-oob-collector
   ```

3. Remove credentials dedicated to this release. Keep any credentials, Secrets, sync resources, and secret stores shared with other deployments.

   - **Vault Secrets Operator (VSO) or External Secrets Operator (ESO).** Remove the relevant `VaultStaticSecret` or `ExternalSecret` resources first. If deployment automation manages them, remove them from its configuration as well. Then remove the dedicated source values from Vault or OpenBao. As long as the sync resource exists, the operator can recreate its Kubernetes Secret. Check which Secrets remain and delete any unused ones left by the operator. See [Sync the Secrets into Kubernetes](credentials.md#4-sync-the-secrets-into-kubernetes) for the resource names and source paths used in the examples.
   - **Manually managed Secrets.** Delete each unused Secret directly. Replace the example name with the name of the Secret you want to remove.

   ```bash
   SECRET='fleet-intelligence-service-key'
   kubectl -n "$NAMESPACE" delete secret "$SECRET"
   ```

4. Revoke unused credentials through their issuing system and remove the local credential files for this release. Keep any files used by another deployment.
