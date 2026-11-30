# Installation

Install the collector on Kubernetes with its Helm chart. By default, the chart runs three workloads: the OOB collector, NICo hardware health, and a telemetry gateway that forwards NICo's metrics and logs to Fleet Intelligence.

For DEB/RPM installations, use the [Linux package guide](host-installation.md).

For a NICo-managed site, use [endpoint source configuration](configuration.md#endpoint-source) to configure the target source and mount its OAuth2 client credential files.

## Prerequisites

- A Kubernetes context with permission to deploy the chart and read the two Secrets in your chosen namespace. The installer checks for an existing Helm release and namespace, and creates the namespace or file-backed Secrets when needed. Its verification checks need access to Deployments, pods, and pod logs. Read access to ReplicaSets and events helps diagnose failures. The manual Helm path can use namespaces and Secrets your administrator provisions for you.
- Helm 3 or 4 and `kubectl`. The interactive installer also needs Bash 3.2 or later, `curl`, and an interactive terminal.
- Network access from the pods to each BMC's Redfish HTTPS port and to Fleet Intelligence over HTTPS. Your install machine needs access to the NGC chart repository, and the cluster needs access to the workload image registry.
- One BMC to verify first. Have its hardware type, IP address, physical BMC MAC address, Redfish port, and login ready. Add the rest once inventory and health telemetry are visible.
- A private BMC credentials JSON file and a [service key](credentials.md#get-a-service-key) for Fleet Intelligence with the **Enroll Machines** scope, or provisioned Kubernetes Secrets containing those values. See [Prepare credentials and Secrets](#create-the-secrets).

## Plan your installation

For a new deployment, use the `fleet-intelligence` namespace, the `fleet-intelligence-oob-collector` release name, and the Fleet Intelligence production endpoint at `https://data.fleet-intelligence.nvidia.com`. Use Redfish HTTPS port `443` unless your BMC listens on a different port. Verify your cluster with `kubectl config current-context`.

Use the [interactive installer](#interactive-installation) to set up inventory and health together on BMCs without existing NICo coverage. If NICo already monitors those BMCs, see [Keep an existing NICo deployment](#keep-an-existing-nico-deployment). To change an installed release, use its [saved Helm values](#change-settings-after-installation).

## Configure NICo hardware health

For your first installation, use the bundled NICo and telemetry gateway with the chart defaults. The OOB collector uploads inventory and attestation. NICo uses the same BMC targets and credentials to collect sensor readings and BMC events. The gateway forwards health metrics and logs to Fleet Intelligence. You supply one target list, credentials file, and service key for the deployment.

The defaults give you sensor readings, leak detection where supported, automatic BMC event streaming with polling fallback, and reachability and resource status. NICo and the OOB collector each make their own BMC requests. After verifying the first BMC, tune collection if your hardware or operational requirements call for it. Set overrides under `nicoHardwareHealth.config` in your Helm values. NICo generates its configuration when its pod starts. See [NICo collection controls](configuration.md#nico-collection-controls).

### Keep an existing NICo deployment

Check whether your existing NICo monitors the BMC MACs you plan to add and already sends the expected health data to Fleet Intelligence. A second NICo instance for the same BMCs adds Redfish traffic and can send duplicate health telemetry.

For a new OOB collector release that will use your existing NICo for health, follow the [manual Helm steps](#choose-a-chart-version) and add this block to your values file before installing:

```yaml
nicoHardwareHealth:
  enabled: false
otelGateway:
  enabled: false
```

The chart runs inventory and attestation in this mode. Keep managing health targets, credentials, and export in your existing NICo deployment. Verify the new inventory upload and confirm that health telemetry continues through your existing path. When upgrading a release that already owns NICo and its gateway, start from that release's saved values to retain its component settings.

#### Roll back a separately managed NICo

1. Before editing, identify the configuration your existing NICo deployment uses and save a private copy of the working file. If Helm or another deployment tool manages that file, save the working values or configuration revision instead. Record the current telemetry destination so you can verify it after restoring.
2. If the change causes problems, restore that copy or revision through the same deployment tool. For a NICo service that reads a local file, restore it at its original path with its original ownership and permissions, then restart that service.
3. Check the NICo startup logs and confirm that fresh readings for the BMC MAC arrive at the original destination.

## Interactive installation

Run the installer from a terminal:

```bash
curl --fail --silent --show-error \
  https://raw.githubusercontent.com/dsx-ai-factory/fleet-intelligence-oob-collector/main/install.sh | bash
```

Use a terminal at least 80 columns wide and 24 rows high for the Unicode UI. Use arrows and Enter to select an option, or press its number. Enter accepts a displayed default. Esc cancels from menus and Ctrl-C cancels from any prompt. The installer uses plain prompts when the terminal UI is unavailable. Pass `--ascii` for basic borders, `--plain` for text prompts, or `--tui` to require the terminal UI.

Choose **Basic (recommended)** for a first install with one BMC. Basic uses your current Kubernetes context, the latest stable chart release in NGC, and the [recommended deployment settings](#plan-your-installation). It asks for a context or exact chart version if it cannot find one. You can find chart versions in the [NGC chart listing](https://catalog.ngc.nvidia.com/orgs/nvidia/teams/fleet-intelligence/helm-charts/fleet-intelligence-oob-collector).

1. **Setup.** Press Enter to use the bundled NICo and telemetry gateway for a BMC without NICo coverage. If NICo already monitors the BMC, choose Yes for the manual Helm steps to keep your existing deployment.
2. **Target.** Enter the BMC IP address and its physical MAC address. See the defaults below. If Redfish listens on a different port, choose **Advanced** or export `FLEETINT_INSTALL_BMC_PORT` before starting Basic.
3. **Access.** Choose a source for the BMC credentials and the Fleet Intelligence service key. For new Secrets, choose `file` and enter the absolute paths to your private files. For provisioned Secrets, choose `existing`. Basic uses `fleet-intelligence-bmc-credentials` with key `credentials.json` and `fleet-intelligence-oob-collector-agent-token` with key `agent-token`, unless you [export different names or keys](#set-installer-defaults-from-environment-variables).
4. **Review.** Check the cluster, chart version, target, and Secret sources before choosing Yes. Enter advances through review pages. The final confirmation defaults to No.

| Basic target setting | Default when you leave its environment variable unset |
| --- | --- |
| Redfish port | `443` |
| Hardware type | `unknown` |
| Credentials profile | `bmc` |

If you use the `compute` profile from the [credentials example below](#create-the-secrets), set `FLEETINT_INSTALL_BMC_CREDENTIALS_PROFILE=compute` or choose that profile in Advanced.

Choose **Advanced** to set a hardware type or Redfish port, use a different credentials profile, configure compute zones or node groups, add labels or more BMCs, or customize the deployment and Secrets at the prompts. Match the profile name to your credentials JSON. Leave it blank only if a per-MAC override supplies both login fields. See [Target fields](configuration.md#targets) for the available settings.

The installer checks for an existing release before asking you to confirm. For a new release, it downloads the exact chart version shown on the review screen and uses that package for validation and installation. It waits for the namespace to become active and checks the Secret references. You can reuse an existing namespace and Secrets or create them during setup.

Once Helm returns, the installer checks the collector, NICo, and gateway Deployments. It then waits up to six minutes for the collector's logs to confirm that Fleet Intelligence accepted an inventory upload. The check confirms at least one accepted upload. Follow [Verify](#verify) to confirm fresh inventory and health telemetry for each BMC.

Both the terminal UI and plain mode show progress and recent workload warnings. In the terminal UI, the final panel opens on **Checks** and marks the checks that passed. Press **2** for **Logs**. Use Left and Right to switch between Kubernetes, collector, NICo, and gateway output, and Up and Down to change pages. Press **1** to return to the checks or **Enter** to close the panel and return to the terminal output. Plain mode prints `[OK]` beside completed checks and exits after printing the result.

If Helm fails, a Deployment does not finish rolling out, or the installer cannot confirm an inventory upload, it shows completed checks alongside the failure and available diagnostics. Those diagnostics include pod status, Kubernetes warning events, and recent workload logs for the release. Resources remain in the cluster for diagnosis.

After correcting the problem, rerun the installer if Helm has no release under that name. The installer reuses the namespace and Secrets from the first attempt. If Helm already has a release under that name, including a failed release, retrieve its [saved values](#change-settings-after-installation) and use them to recover it.

To open a workflow directly, replace `bash` in the install command with `bash -s -- --basic` or `bash -s -- --advanced`. Combine it with a display option such as `bash -s -- --basic --plain`. To run from a reviewed commit, replace `main` in the URL with the full commit SHA.

### Set installer defaults from environment variables

Export variables in the terminal before running the installer. Basic uses the supplied settings directly, skips any file path or BMC address and MAC prompts you have filled in, and notes that it loaded environment defaults on the review screen. Advanced displays each loaded default and its source, for example `From environment: FLEETINT_INSTALL_NAMESPACE`. Press Enter to accept it, or enter or select a different value. Both workflows ask you to review and confirm before applying changes.

```bash
export FLEETINT_INSTALL_KUBE_CONTEXT="$(kubectl config current-context)"
export FLEETINT_INSTALL_NAMESPACE=fleet-intelligence
export FLEETINT_INSTALL_BMC_KIND=compute
export FLEETINT_INSTALL_BMC_IP=192.0.2.10
export FLEETINT_INSTALL_BMC_MAC=02:00:00:00:00:01
export FLEETINT_INSTALL_BMC_CREDENTIALS_PROFILE=compute
export FLEETINT_INSTALL_BMC_CREDENTIALS_FILE=/secure/path/to/credentials.json
export FLEETINT_INSTALL_SERVICE_KEY_FILE=/secure/path/to/service-key

curl --fail --silent --show-error \
  https://raw.githubusercontent.com/dsx-ai-factory/fleet-intelligence-oob-collector/main/install.sh | bash
```

Replace the sample BMC IP, MAC, profile, and file paths with your own. With `curl | bash`, export the variables before the pipeline so the Bash process receives them.

| Deployment variable | Setting it supplies |
| --- | --- |
| `FLEETINT_INSTALL_KUBE_CONTEXT` | Kubernetes context name |
| `FLEETINT_INSTALL_NAMESPACE` | Kubernetes namespace |
| `FLEETINT_INSTALL_RELEASE` | Helm release name |
| `FLEETINT_INSTALL_CHART_VERSION` | Exact chart version, such as `1.2.3`. When unset, the installer looks up the latest stable release. |
| `FLEETINT_INSTALL_BACKEND_URL` | Fleet Intelligence HTTPS origin, without a path |
| `FLEETINT_INSTALL_COMPUTE_ZONE` | Default compute zone for all targets |
| `FLEETINT_INSTALL_NODE_GROUP` | Default node group for all targets |

| First BMC variable | Setting it supplies |
| --- | --- |
| `FLEETINT_INSTALL_BMC_KIND` | `compute`, `nvswitch`, `power_shelf`, or `unknown` |
| `FLEETINT_INSTALL_BMC_IP` | BMC IPv4 or IPv6 address without a scheme or port |
| `FLEETINT_INSTALL_BMC_MAC` | Physical BMC MAC address |
| `FLEETINT_INSTALL_BMC_PORT` | Redfish HTTPS port |
| `FLEETINT_INSTALL_BMC_NAME` | Display name |
| `FLEETINT_INSTALL_BMC_CREDENTIALS_PROFILE` | Profile name in the credentials JSON file |
| `FLEETINT_INSTALL_BMC_COMPUTE_ZONE` | Compute zone override for this BMC |
| `FLEETINT_INSTALL_BMC_NODE_GROUP` | Node group override for this BMC |

Use Advanced to enter target labels or add BMCs beyond the first one.

| Secret variable | Setting it supplies |
| --- | --- |
| `FLEETINT_INSTALL_BMC_CREDENTIALS_FILE` | Absolute path to the private credentials JSON file. Selects the file source by default. |
| `FLEETINT_INSTALL_BMC_CREDENTIALS_SECRET_NAME` | BMC credentials Secret name |
| `FLEETINT_INSTALL_BMC_CREDENTIALS_SECRET_KEY` | Key in the BMC credentials Secret |
| `FLEETINT_INSTALL_SERVICE_KEY_FILE` | Absolute path to the private service key file. Selects the file source by default. |
| `FLEETINT_INSTALL_SERVICE_KEY_SECRET_NAME` | Name of the Kubernetes Secret that holds the service key |
| `FLEETINT_INSTALL_SERVICE_KEY_SECRET_KEY` | Key within that Kubernetes Secret |
| `FLEETINT_INSTALL_IMAGE_PULL_SECRET` | Name of an existing image-pull Secret in the chosen namespace |

Keep passwords and service keys in private files or Kubernetes Secrets. To reuse an existing Secret, leave its file variable unset and set its name and key if they differ from the defaults. In Basic, setting a Secret name or key without a file makes `existing` the default for that Secret.

Unset or empty variables use the normal prompts and defaults. To omit a value supplied by the environment, unset its variable before running the installer. If an environment value fails prompt validation, the installer names the variable to correct or unset before retrying.

## Choose a chart version

Choose a version from the [NGC chart listing](https://catalog.ngc.nvidia.com/orgs/nvidia/teams/fleet-intelligence/helm-charts/fleet-intelligence-oob-collector) and open the matching version of the [published collector documentation](https://docs.nvidia.com/fleet-intel/oob-collector) before creating any Secrets. Continue with that version's guide so the Secret names and keys match your chart. For example, for chart `1.0.0`, read `docs/installation.md` at the `v1.0.0` Git tag.

Set the chart version in the shell where you'll run Helm. Replace `<chart-version>` with the version you chose, using the chart's spelling without a leading `v`.

```bash
export OOB_CHART_VERSION='<chart-version>'
```

## Set up your shell

List the available contexts, then set `KUBE_CONTEXT` to the one you want to use. Use the namespace and release name for your deployment.

```bash
kubectl config get-contexts
export KUBE_CONTEXT='your-cluster-context'
export NAMESPACE=fleet-intelligence
export RELEASE=fleet-intelligence-oob-collector
```

If you are setting up a new namespace, create it:

```bash
kubectl --context "$KUBE_CONTEXT" create namespace "$NAMESPACE"
```

Create a private working directory. The `chmod` command also protects the directory if it already exists.

```bash
mkdir -m 700 -p ~/fleetint-oob && chmod 700 ~/fleetint-oob && cd ~/fleetint-oob
```

The examples use filenames relative to this directory. Before continuing in a new terminal, enter the directory and set the context, namespace, release name, and chart version again.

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

If you use the interactive installer, save your service key to a private file with mode `0600`, without a trailing newline. Select the files when the installer asks for the BMC credentials and service key.

For manual installation, create the credentials Secret and paste the service key when prompted. The key isn't echoed or saved to disk.

```bash
kubectl --context "$KUBE_CONTEXT" -n "$NAMESPACE" create secret generic fleet-intelligence-bmc-credentials \
  --from-file=credentials.json

printf 'Service key: '; read -rs SERVICE_KEY; echo
printf '%s' "$SERVICE_KEY" | kubectl --context "$KUBE_CONTEXT" -n "$NAMESPACE" create secret generic \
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
      address: 192.0.2.10         # Required. BMC IP address, without a scheme or port.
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
helm install "$RELEASE" \
  fleet-intelligence-oob-collector \
  --repo https://helm.ngc.nvidia.com/nvidia/fleet-intelligence \
  --version "$OOB_CHART_VERSION" \
  --kube-context "$KUBE_CONTEXT" --namespace "$NAMESPACE" \
  --values values.yaml --wait --timeout 10m
```

For Helm 4, replace `--wait` with `--wait=legacy --server-side=false`. If you pull images through a private registry mirror, set `imagePullSecrets` and authenticate Helm to the chart registry as your organization requires. Collector and NICo image tags default to the chart version; see [workload settings](configuration.md#workload-settings).

## Verify

1. Watch the pods start. Image pulls can take a few minutes. The examples use the default release name in workload names. If you chose a custom release name, look up its Deployments with the same label selector using `kubectl get deployments` and use those names.

   ```bash
   kubectl --context "$KUBE_CONTEXT" -n "$NAMESPACE" get pods -w \
     -l "app.kubernetes.io/instance=$RELEASE"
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
   kubectl --context "$KUBE_CONTEXT" -n "$NAMESPACE" logs --follow deployment/fleet-intelligence-oob-collector
   ```

   Look for `backend enrollment succeeded` and `first inventory upload accepted in this cycle`. The first upload can take several minutes, depending on the number of BMCs, their response times, and whether collection needs a retry. If you see warnings or errors while you wait, use [Troubleshoot](#troubleshoot) to decide what to check. Press Ctrl+C once you've seen the first upload or identified a failure.

3. If you enabled the collector, find each BMC's MAC under Machines in Fleet Intelligence and check that its inventory shows the expected hardware.

4. If you enabled NICo, verify telemetry delivery. Look for recent BMC sensor readings for the configured machines and confirm that expected BMC log events arrive. Check in Fleet Intelligence when using the bundled gateway, or at your configured OTLP destination when using an external collector.

   If telemetry is missing, check NICo and the bundled gateway logs. Skip the second command if you disabled the gateway.

   ```bash
   kubectl --context "$KUBE_CONTEXT" -n "$NAMESPACE" logs deployment/nico-hardware-health
   kubectl --context "$KUBE_CONTEXT" -n "$NAMESPACE" logs deployment/fleet-intelligence-oob-collector-otel-gateway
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
kubectl --context "$KUBE_CONTEXT" -n "$NAMESPACE" describe pod "$POD"
kubectl --context "$KUBE_CONTEXT" -n "$NAMESPACE" logs "$POD" --container "$CONTAINER"
kubectl --context "$KUBE_CONTEXT" -n "$NAMESPACE" logs "$POD" --container "$CONTAINER" --previous
```

If startup stalls, use the affected Deployment's name to check its conditions.

```bash
DEPLOYMENT='your-deployment-name'
kubectl --context "$KUBE_CONTEXT" -n "$NAMESPACE" describe deployment "$DEPLOYMENT"
```

If the Deployment reports `ProgressDeadlineExceeded`, Kubernetes detected that the rollout stopped making progress. Use the pod events and logs to identify the cause.

If the pods run but collection fails, check the collector log. Per-BMC problems are logged at `warn` with `bmc_mac`, `bmc_address`, and the reason. Set the collector log level to `debug` to also see healthy per-BMC results.

| Log message or symptom | What it means and what to check |
| --- | --- |
| Enrollment fails with HTTP `401` or `403` | Fleet Intelligence refused the enrollment request. The affected workload exits and Kubernetes retries startup. Check that the service key is valid, has the **Enroll Machines** scope, and belongs to the intended organization. Check `backend.url` as well. |
| `retrying failed inventory targets after a delay` | The collector will retry the affected BMCs once after about five minutes. Check earlier warnings for the affected MAC and the cause. If Redfish rejected the login, check the target's `credentialsProfile`, its MAC override, and the BMC account. |
| `backend JWT rejected; enrolling again before retry` | An inventory upload received HTTP `401`. The collector re-enrolls and retries the upload once. If that fails, check the service key and backend URL. |
| `backend rejected inventory node` or `inventory mini-batch export failed` | The backend rejected a node or the batch could not be uploaded. The collector continues with later batches when possible. Check the logged reason and MAC for a node rejection, or the error and backend connectivity for a batch failure. |
| The gateway reports repeated telemetry export errors | Inspect the HTTP status or connection error in the gateway log. Check backend connectivity and certificate trust from the cluster. For HTTP `401`, the gateway attempts to re-enroll and replay the request once when it can. If enrollment fails, check the service key and backend URL. |

If the Helm command fails, render the chart locally to see download, values validation, or template errors:

```bash
helm template "$RELEASE" fleet-intelligence-oob-collector \
  --repo https://helm.ngc.nvidia.com/nvidia/fleet-intelligence \
  --version "$OOB_CHART_VERSION" --namespace "$NAMESPACE" \
  --values values.yaml --debug
```

<a id="update-an-installation"></a>

## Change settings after installation

Run these steps from `~/fleetint-oob` with the release's context, namespace, name, and chart version set as in [Set up your shell](#set-up-your-shell). If you used the installer or need to recover a failed release, retrieve the release's saved values before changing anything:

```bash
SAVED_VALUES="$(mktemp ./saved-values.XXXXXX)" &&
  helm get values "$RELEASE" --kube-context "$KUBE_CONTEXT" \
    -n "$NAMESPACE" --output yaml > "$SAVED_VALUES" &&
  printf 'Saved release values in %s\n' "$SAVED_VALUES"
```

Use the saved file as your working values file when you update the release. Substitute its path for `values.yaml` in the Helm command.

### Update credentials

For Secrets synced from Vault or OpenBao, change the value at the source and let the operator sync it. For Secrets you manage by hand, use these commands to update the configured keys in place. Server-side apply with the field manager below avoids writing the updated values to a last-applied annotation.

To change BMC logins, edit `credentials.json`, then run:

```bash
kubectl --context "$KUBE_CONTEXT" -n "$NAMESPACE" create secret generic fleet-intelligence-bmc-credentials \
  --from-file=credentials.json --dry-run=client -o yaml |
  kubectl --context "$KUBE_CONTEXT" -n "$NAMESPACE" apply --server-side --force-conflicts \
    --field-manager=fleetint-oob-install -f -
```

To replace the service key, use the Secret name and data key your release already uses. The example below matches the values file in this guide. See [Fleet Intelligence connection](configuration.md#fleet-intelligence-connection) for the chart defaults.

```bash
SECRET='fleet-intelligence-service-key'
SECRET_KEY='service-key'
printf 'Service key: '; read -rs SERVICE_KEY; echo
printf '%s' "$SERVICE_KEY" | kubectl --context "$KUBE_CONTEXT" -n "$NAMESPACE" create secret generic \
  "$SECRET" --from-file="$SECRET_KEY=/dev/stdin" \
  --dry-run=client -o yaml |
  kubectl --context "$KUBE_CONTEXT" -n "$NAMESPACE" apply --server-side --force-conflicts \
    --field-manager=fleetint-oob-install -f -
unset SERVICE_KEY
```

If you previously managed either Secret using client-side `kubectl apply`, its `last-applied-configuration` annotation can still contain credential data. After a successful update, remove that annotation from each affected manually managed Secret. Set `SECRET` to its name. This command reports the Secret name without displaying the annotation.

```bash
SECRET='fleet-intelligence-service-key'
kubectl --context "$KUBE_CONTEXT" -n "$NAMESPACE" annotate secret "$SECRET" kubectl.kubernetes.io/last-applied-configuration-
```

Follow [Rotation and ownership](credentials.md#rotation-and-ownership) for reload timing and restart commands.

### Add BMCs or change settings

Add the new entries under `inventory.targets` in `values.yaml`, keeping the BMCs you still collect. If a new BMC needs a new login, [update the credentials](#update-credentials) first. Use the [install command](#install) with `helm upgrade` in place of `helm install` and keep the installed chart version. Then [verify the rollout](#verify-an-update). Target changes restart the collector and NICo.

### Upgrade the chart

Check the installed version:

```bash
helm list --kube-context "$KUBE_CONTEXT" -n "$NAMESPACE" --filter "^${RELEASE}$"
```

Read the [OOB Collector documentation](https://docs.nvidia.com/fleet-intel/oob-collector) for the new chart version and confirm that the chart points to the Secret containing your service key. See [Fleet Intelligence connection](configuration.md#fleet-intelligence-connection) for the default Secret name and key.

Set `OOB_CHART_VERSION` to the new chart version and use the [install command](#install) with `helm upgrade` in place of `helm install`. Then [verify the rollout](#verify-an-update).

### Verify an update

After Helm returns, follow the latest rollout of each Deployment in the release. This reports progress while Kubernetes starts the updated pods.

```bash
kubectl --context "$KUBE_CONTEXT" -n "$NAMESPACE" rollout status deployment \
  -l "app.kubernetes.io/instance=$RELEASE" --timeout=10m
```

When the rollouts complete, repeat [Verify](#verify) for the affected workloads and targets. If a rollout stalls, see [Troubleshoot](#troubleshoot).

### Roll back bundled NICo health settings

1. Before editing NICo settings, find the working release revision and its chart version with `helm history`. Set `NICO_GOOD_REVISION` to that revision number and save its values from a private directory. You can also do this after a failed change if the working revision is still in Helm history.

   ```bash
   helm history "$RELEASE" --namespace "$NAMESPACE" --kube-context "$KUBE_CONTEXT"

   NICO_GOOD_REVISION='<working-revision>'
   NICO_VALUES_BACKUP="$(mktemp ./collector-values.before-nico.XXXXXX)" &&
     helm get values "$RELEASE" --revision "$NICO_GOOD_REVISION" --namespace "$NAMESPACE" \
       --kube-context "$KUBE_CONTEXT" --output yaml > "$NICO_VALUES_BACKUP" &&
     printf 'Saved working values in %s\n' "$NICO_VALUES_BACKUP"
   ```

2. If the change causes problems, restore the previous `nicoHardwareHealth` settings in your deployment's values file. Remove any NICo keys you added that were absent in the backup. If you changed only NICo and made no other edits, you can use the backup as the entire `--values` file.
3. Use the [install command](#install) with `helm upgrade` in place of `helm install` and pass the restored values and the same chart version, release, namespace, and context. NICo generates its runtime configuration when its pod starts. If you manage Helm values in source control, restore those settings there as well so a later deployment keeps the rollback.
4. Follow [Verify](#verify) to check NICo startup and confirm that fresh health telemetry reaches Fleet Intelligence. Keep the existing BMC credentials and service key Secrets in place.

## Disconnect an individual machine

Before you delete a machine in Fleet Intelligence (the Delete Machine flow), remove it from every collector that monitors it. Otherwise the next collection cycle reports it again. Data that was already uploaded stays in Fleet Intelligence.

If your values file is generated by configuration management, make the change there too, so the machine doesn't come back on the next deploy. Substitute your own resource names in the commands below.

1. In your values file, find the target with the machine's BMC `mac` under `inventory.targets` and delete it. If it's the last target, [uninstall the collector](#uninstall-the-oob-collector) instead, because the target list can't be empty.
2. [Apply the updated values](#add-bmcs-or-change-settings) to the release. The collector and NICo restart with the new target list.
3. Wait for both to finish restarting:

   ```bash
   kubectl --context "$KUBE_CONTEXT" -n "$NAMESPACE" rollout status deployment/fleet-intelligence-oob-collector --timeout=10m
   kubectl --context "$KUBE_CONTEXT" -n "$NAMESPACE" rollout status deployment/nico-hardware-health --timeout=10m
   ```

Skip the NICo command if NICo is disabled. Then confirm that the release's ConfigMap no longer contains the machine's MAC, and check the [collector logs](#verify) to make sure the remaining targets still work. A few uploads that were already in progress may still arrive after the restart.

Keep the shared credentials Secret. If the machine had its own MAC override in the credentials file, you can remove it once nothing else uses it.

## Uninstall the OOB collector

Uninstalling stops collection for every target in the release. Data that was already uploaded stays in Fleet Intelligence. Substitute your own release name if it differs, and turn off any automation that would reinstall the release.

1. Record the BMC credentials and service key Secret names used by the release. Save the effective values to a separate private file:

   ```bash
   UNINSTALL_VALUES="$(mktemp ./uninstall-values.XXXXXX)" &&
     helm get values "$RELEASE" --all --output yaml \
       --kube-context "$KUBE_CONTEXT" -n "$NAMESPACE" > "$UNINSTALL_VALUES"
   ```

   Check `credentials.existingSecret` and the [service key Secret reference](configuration.md#fleet-intelligence-connection) before deleting anything.

2. Remove the Helm release, including its OOB collector, NICo hardware health, and OpenTelemetry gateway:

   ```bash
   helm uninstall "$RELEASE" --kube-context "$KUBE_CONTEXT" -n "$NAMESPACE" --wait --timeout 10m
   ```

3. Verify that no pods remain for the release:

   ```bash
   kubectl --context "$KUBE_CONTEXT" -n "$NAMESPACE" get pods -l "app.kubernetes.io/instance=$RELEASE"
   ```

4. Remove credentials dedicated to this release. Keep any credentials, Secrets, sync resources, and secret stores shared with other deployments.

   - **Vault Secrets Operator (VSO) or External Secrets Operator (ESO).** Remove the relevant `VaultStaticSecret` or `ExternalSecret` resources first. If deployment automation manages them, remove them from its configuration as well. Then remove the dedicated source values from Vault or OpenBao. As long as the sync resource exists, the operator can recreate its Kubernetes Secret. Check which Secrets remain and delete any unused ones left by the operator. See [Sync the Secrets into Kubernetes](credentials.md#4-sync-the-secrets-into-kubernetes) for the resource names and source paths used in the examples.
   - **Manually managed Secrets.** Delete each unused Secret directly. Replace the example name with the name of the Secret you want to remove.

   ```bash
   SECRET='fleet-intelligence-service-key'
   kubectl --context "$KUBE_CONTEXT" -n "$NAMESPACE" delete secret "$SECRET"
   ```

5. Revoke unused credentials through their issuing system and remove the local credential files for this release. Keep any files used by another deployment.
