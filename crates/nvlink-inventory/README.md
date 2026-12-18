# NVLink Inventory

This crate discovers NMX-C controllers from configured NVOS endpoints, collects the reduced NMX-C identity catalog, reads physical switch ASIC GUIDs from NVUE, and resolves Fleet Intelligence component-to-domain claims.

It uses the official generated NMX-C gRPC client from the pinned `libnmxc` dependency. The generated client is selected instead of the hand-written `Nmxc` trait because the official protobuf exposes `GetSwitchInfoList` but that convenience trait does not.

Membership requires normalized, nonzero, complete GPU or physical NVLink ASIC GUID-set equality. NMX-C domain UUID, chassis placement, and partial overlap are insufficient. Every NMX-C response must preserve the `Hello` domain UUID, application UUID, and application version. The complete catalog is read twice, normalized, and checked against its reported node and device counts before any active claim is emitted.

Each NMX-C compute or switch node carries a `memberships` array. The snapshot controller owns the domain UUID, and the parent node owns the NMX-C location and GPU or ASIC UID set; memberships do not repeat those fields. Nested `physicalDevices` contains the independently collected Redfish or NVUE UID and, for GPUs, its Redfish processor UUID for backend canonical-entity resolution. The membership reason code records the exact-set matching rule. A verified, unresolved, or conflicting target claim is attached to every NMX-C node it concerns; an NMX-C-only node has an empty array. Configured targets that cannot be associated with any NMX-C node, including targets with unavailable physical identity evidence, are reported once in the batch-level `unmatchedTargets` array because they cannot be assigned to a domain snapshot.

The crate does not collect rack entities, NMX-C partitions, domain state, ports, or links. Redfish inventory remains in `bmc-inventory`; the runtime passes only fresh GPU identity evidence from the current sequential collection cycle. A fabric snapshot remains valid for the configured cycle interval plus one hour.
