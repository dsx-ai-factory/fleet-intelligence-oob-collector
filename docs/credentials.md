# Credentials

The Helm chart doesn't hold any secrets itself. It reads two Kubernetes Secrets that you create in advance:

| Secret contents | Key | Used by |
| --- | --- | --- |
| BMC credentials file (JSON) | `credentials.json` | The collector and NICo, mounted at `/run/secrets/bmc/credentials.json` |
| Service key for Fleet Intelligence | `service-key` in these examples | The collector and bundled gateway (`FLEETINT_SERVICE_KEY`) |

You can create these Secrets by hand, as shown in [Installation](installation.md#create-the-secrets). This page covers the alternative: keeping the values in Vault or OpenBao and letting a secrets operator copy them into Kubernetes. [Rotation and ownership](#rotation-and-ownership) applies either way.

Three separate logins are involved, and it helps to keep them apart:

- **The secrets operator** signs in to Vault or OpenBao with its Kubernetes ServiceAccount. The collector and NICo never talk to Vault or OpenBao.
- **The collector and NICo** sign in to BMCs with the usernames and passwords in the credentials file.
- **The collector and gateway** each exchange the service key for their own Fleet Intelligence session JWT, which authenticates subsequent backend requests. They reuse the service key when they need to enroll again.

For Linux installations, use [host configuration](host-configuration.md#bmc-credentials) for local credential files. The [rotation and ownership](#rotation-and-ownership) reference below applies to both deployment methods.

NICo discovery uses OAuth2 client credentials for the NICo REST API and an mTLS client identity for the BMC proxy. The local BMC password workflow below applies to static targets. See [target source configuration](configuration.md#target-source) for NICo setup.

## Before you start

### Get a service key

In the NGC portal for your organization, go to **Organization > Service Keys > Create Service Key**. Select **Fleet Intelligence** as the service and **Enroll Machines** as the scope. Ask your organization administrator for a key if you need one.

Keep the key free of surrounding whitespace so the gateway can use it as stored. The collector trims surrounding whitespace and rejects an empty result.

### Set up a secrets operator

Pick one operator for each Secret. The examples pair Vault with the Vault Secrets Operator (VSO) and OpenBao with the External Secrets Operator (ESO):

| Secrets manager | Server setup | Operator setup |
| --- | --- | --- |
| Vault | [Vault on Kubernetes](https://developer.hashicorp.com/vault/docs/deploy/kubernetes/helm/run) | [Install Vault Secrets Operator](https://developer.hashicorp.com/vault/docs/deploy/kubernetes/vso/installation) |
| OpenBao | [OpenBao on Kubernetes](https://openbao.org/docs/platform/k8s/helm/run/) | [Install External Secrets Operator](https://external-secrets.io/latest/introduction/getting-started/) |

You need a server the cluster can reach over trusted TLS, KV version 2 mounts, Kubernetes authentication, and the operator's CRDs installed.

The commands on this page run against your current `kubectl` context and the namespace in `$NAMESPACE`. Select the collector's cluster and set the namespace as shown in [Installation](installation.md#set-up-your-shell).

The example manifests can't read shell variables, so they name the namespace `fleet-intelligence` directly. If you use a different namespace, change it in each manifest you apply.

## 1. Store the credentials

Prepare your BMC credentials file from [credentials.example.json](https://github.com/dsx-ai-factory/fleet-intelligence-oob-collector/blob/main/credentials.example.json). [Configuration](configuration.md#bmc-credentials-file) explains its profiles and overrides.

Store two entries:

| What | KV mount | Entry | Field |
| --- | --- | --- | --- |
| The whole credentials file, as one string | `bmc` | `collector` | `credentials` |
| The service key | `credentials` | `backend` | `service-key` |

With the provider CLI signed in and both mounts enabled, load them straight from files:

```bash
SECRETS_CLI=vault # Use bao for OpenBao.
"$SECRETS_CLI" kv put -mount=bmc collector \
  credentials=@/secure/path/to/credentials.json
"$SECRETS_CLI" kv put -mount=credentials backend \
  service-key=@/secure/path/to/service-key
```

The `@` form stores each file's contents as a single string, which is what the sync templates expect. Store the whole credentials file in one field; the operator copies it into Kubernetes unchanged. See the [Vault](https://developer.hashicorp.com/vault/docs/commands/kv/put) and [OpenBao](https://openbao.org/docs/commands/kv/put/) CLI references.

## 2. Let the operator read them

Your secrets administrator sets up Kubernetes authentication (including TokenReview access) by following the [Vault Kubernetes auth](https://developer.hashicorp.com/vault/docs/auth/kubernetes) or [OpenBao Kubernetes auth](https://openbao.org/docs/auth/kubernetes/) guide. You then need a read-only policy and a role for the operator. The examples use these names:

| Setting | Vault/VSO | OpenBao/ESO |
| --- | --- | --- |
| Auth mount | `kubernetes` | `kubernetes` |
| Role | `oob-credentials-reader` | `oob-credentials-reader` |
| Namespace | `$NAMESPACE` | `$NAMESPACE` |
| ServiceAccount | `vault-reader` | `openbao-reader` |
| Token audience | `vault` | `vault` |

Create the policy and role. For OpenBao, set `SECRETS_CLI=bao` and `SECRETS_READER_SERVICE_ACCOUNT=openbao-reader`. If you change the audience, change it here and in the manifests in the next steps.

```bash
SECRETS_CLI=vault
SECRETS_READER_SERVICE_ACCOUNT=vault-reader

"$SECRETS_CLI" policy write oob-credentials-reader - <<'EOF'
path "bmc/data/collector" {
  capabilities = ["read"]
}
path "credentials/data/backend" {
  capabilities = ["read"]
}
EOF

"$SECRETS_CLI" write auth/kubernetes/role/oob-credentials-reader \
  bound_service_account_names="$SECRETS_READER_SERVICE_ACCOUNT" \
  bound_service_account_namespaces="$NAMESPACE" \
  audience=vault \
  policies=oob-credentials-reader \
  ttl=1h
```

Policy paths include `data/` (for example `bmc/data/collector`), because that is how KV version 2 names them. The sync manifests in step 4 leave it out.

## 3. Connect the operator to your server

Create the namespace:

```bash
kubectl create namespace "$NAMESPACE" \
  --dry-run=client -o yaml | kubectl apply -f -
```

**Vault/VSO:** edit [auth.yaml](https://github.com/dsx-ai-factory/fleet-intelligence-oob-collector/blob/main/deployments/helm/examples/vault/auth.yaml) with your server address and identity settings. If your server uses a private CA, set `caCertSecretRef` on the `VaultConnection` (see the [VSO API reference](https://developer.hashicorp.com/vault/docs/deploy/kubernetes/vso/api-reference)). Then apply it:

```bash
kubectl apply -f /path/to/auth.yaml
kubectl get vaultconnection,vaultauth --namespace "$NAMESPACE"
```

**OpenBao/ESO:** edit [secret-stores.yaml](https://github.com/dsx-ai-factory/fleet-intelligence-oob-collector/blob/main/deployments/helm/examples/openbao/secret-stores.yaml) with your server, CA, and identity settings. It defines two stores: `openbao-bmc` for the `bmc` mount and `openbao-credentials` for the `credentials` mount. ESO talks to OpenBao through its `vault` provider; see the [OpenBao integration guide](https://external-secrets.io/latest/provider/openbao/).

```bash
kubectl apply -f /path/to/secret-stores.yaml
kubectl get secretstore --namespace "$NAMESPACE"
```

## 4. Sync the Secrets into Kubernetes

Edit the sync manifests for your operator. Set the namespace, auth or store reference, source paths, Secret names, and refresh interval.

| Operator | Credentials file | Service key | Resource type |
| --- | --- | --- | --- |
| VSO | [bmc-secrets.yaml](https://github.com/dsx-ai-factory/fleet-intelligence-oob-collector/blob/main/deployments/helm/examples/vault/bmc-secrets.yaml) | [service-key-secrets.yaml](https://github.com/dsx-ai-factory/fleet-intelligence-oob-collector/blob/main/deployments/helm/examples/vault/service-key-secrets.yaml) | `VaultStaticSecret` |
| ESO | [bmc-secrets.yaml](https://github.com/dsx-ai-factory/fleet-intelligence-oob-collector/blob/main/deployments/helm/examples/openbao/bmc-secrets.yaml) | [service-key-secrets.yaml](https://github.com/dsx-ai-factory/fleet-intelligence-oob-collector/blob/main/deployments/helm/examples/openbao/service-key-secrets.yaml) | `ExternalSecret` (`external-secrets.io/v1`) |

For VSO, also set `rolloutRestartTargets` in `service-key-secrets.yaml` to your release's collector and gateway Deployments, so they restart when the service key changes. If you don't run the gateway, list only the collector.

```bash
kubectl apply -f /path/to/bmc-secrets.yaml
kubectl apply -f /path/to/service-key-secrets.yaml
```

Either operator produces the same two Secrets:

| Secret | Key | Copied from (mount / entry / field) |
| --- | --- | --- |
| `fleet-intelligence-bmc-credentials` | `credentials.json` | `bmc` / `collector` / `credentials` |
| `fleet-intelligence-service-key` | `service-key` | `credentials` / `backend` / `service-key` |

The credentials file is copied exactly, so passwords keep any leading or trailing spaces. The service key is trimmed of surrounding whitespace and newlines, and a missing or blank key stops the sync instead of writing an empty Secret. To change this behavior, see [VSO transformations](https://developer.hashicorp.com/vault/docs/deploy/kubernetes/vso/secret-transformation) or [ESO templates](https://external-secrets.io/latest/guides/templating/).

## 5. Check that the sync worked

Check status and events. None of these commands print secret values.

```bash
# Vault/VSO
kubectl get vaultstaticsecret --namespace "$NAMESPACE"
kubectl describe vaultstaticsecret fleet-intelligence-bmc-credentials \
  fleet-intelligence-service-key \
  --namespace "$NAMESPACE"

# OpenBao/ESO
kubectl get externalsecret --namespace "$NAMESPACE"
kubectl describe externalsecret fleet-intelligence-bmc-credentials \
  fleet-intelligence-service-key \
  --namespace "$NAMESPACE"

kubectl wait --for=condition=Ready \
  externalsecret/fleet-intelligence-bmc-credentials \
  externalsecret/fleet-intelligence-service-key \
  --namespace "$NAMESPACE" --timeout=120s
```

Then confirm each Secret has the right key:

```bash
kubectl get secret fleet-intelligence-bmc-credentials \
  fleet-intelligence-service-key \
  --namespace "$NAMESPACE" \
  -o go-template='{{range .items}}{{.metadata.name}}:{{range $key, $value := .data}} {{$key}}{{end}}{{"\n"}}{{end}}'
```

You should see `credentials.json` in `fleet-intelligence-bmc-credentials` and `service-key` in `fleet-intelligence-service-key`. Wait until both are present before installing the collector.

| Problem | What to check |
| --- | --- |
| The operator can't sign in | The role's ServiceAccount, namespace, and audience |
| Sign-in works, but reading returns `403` | The policy paths and capabilities |

## 6. Install the collector

Follow [Save your values file](installation.md#save-your-values-file) to create `values.yaml` with your BMC targets and a `backend.serviceKey` reference. Use the names and keys from your synced Secrets. The values below match the [credentials-values.yaml](https://github.com/dsx-ai-factory/fleet-intelligence-oob-collector/blob/main/deployments/helm/examples/vault/credentials-values.yaml) and [service-key-values.yaml](https://github.com/dsx-ai-factory/fleet-intelligence-oob-collector/blob/main/deployments/helm/examples/vault/service-key-values.yaml) examples and work with either operator.

```yaml
credentials:
  existingSecret: fleet-intelligence-bmc-credentials
  secretKey: credentials.json
backend:
  serviceKey:
    existingSecret: fleet-intelligence-service-key
    secretKey: service-key
```

Then [install the collector](installation.md#install) and [verify collection](installation.md#verify).

## Rotation and ownership

When NICo health uses the optional Unix socket API, the collector manages BMC sessions. It reads the credentials file before each new login. A password rejection in inventory, attestation or the session API blocks the same credentials on that BMC for the rest of the cycle. A token rejection leaves password access unchanged. After a session login returns `401`, subsequent token requests skip the rejected credentials until the username or password changes. A valid cached session can continue working across a password change.

To rotate a BMC password or service key, replace it where it was issued, then update the credentials used by your deployment. On Linux hosts, update the protected files described in [host configuration](host-configuration.md#configuration-files-and-permissions) and retain their ownership and permissions. In Kubernetes, update the secrets manager or Secret; an operator syncs the new value on its next refresh (`refreshAfter` for VSO, `refreshInterval` for ESO).

What happens next depends on what changed:

| Change | What you need to do |
| --- | --- |
| BMC passwords in the credentials file | Nothing. On Kubernetes, an updated Secret usually reaches the pods within a minute or two. The collector reads the file at the start of each collection cycle, and NICo picks up changes on its own. Once a BMC rejects a password, NICo stops sending it requests and tries the current file again after a cooldown of up to five minutes. If a BMC rejects a password during attestation, the collector reloads the file and retries once if the password changed. It also reloads the file before retrying BMCs that failed earlier in the cycle. |
| NICo proxy CA bundle, client certificate, or key | Replace the mounted files. The collector rereads them when each inventory or attestation phase starts, including retry phases. If inventory retry cannot reload the TLS files, the collector reports the held inventory results without retrying with an old client. In-flight requests retain their existing client. Keep the private key readable only by the service identity. |
| Service key | Restart the collector and gateway, because they read the service key at startup. On Kubernetes, the VSO service key example does this for you. With ESO, a manually managed Secret, or a Linux service key file, restart them yourself (below). |
| Kubernetes targets or other Helm values | Run `helm upgrade`. The chart restarts the workloads whose configuration changed: target changes restart the collector and NICo, and gateway settings restart the gateway. |
| Linux targets, NICo controls, or service environment settings | Restart the affected services so they apply the shared settings together. `sudo systemctl restart fleetint-oob.target` restarts the bundled stack. NICo regenerates its configuration when its service starts. |

Restart after a service key change on Linux:

```bash
sudo systemctl restart fleetint-oob-collector.service fleetint-otel-gateway.service
```

On Kubernetes:

```bash
kubectl rollout restart deployment/fleet-intelligence-oob-collector \
  --namespace "$NAMESPACE"
kubectl rollout restart deployment/fleet-intelligence-oob-collector-otel-gateway \
  --namespace "$NAMESPACE"
```

Use your release's Deployment names, and skip the gateway if it's disabled. You don't need to do anything for the short-lived Fleet Intelligence sessions; the collector and gateway renew those themselves.

For Kubernetes, see [Uninstall the OOB collector](installation.md#uninstall-the-oob-collector) to remove sync resources, source values, and unused Secrets. On Linux, package removal/purge retains operator-created credential files, including the service key file. Retire credentials at their source and remove unused local files explicitly.
