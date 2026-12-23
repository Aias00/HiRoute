# Enterprise Kubernetes deployment

Follow the [cluster startup guide](../../docs/enterprise-kubernetes.zh-CN.md) to supply PostgreSQL, Redis, TLS material and matching Linux images. Apply the manifests in stages.

1. `bootstrap.yaml` initializes the database schema.
2. `management.yaml` starts the management service. Publish the first Plan and issue employee access.
3. `gateway.yaml` starts a two-replica Gateway Deployment. Verify authenticated configuration, request handling and matching PostgreSQL usage before opening client traffic.

Gateways always deliver usage directly to Management through bounded in-memory queues. Pod replacement starts a fresh queue; process failure, an exhausted buffer or an unavailable Management service during shutdown can lose pending usage. Monitor queue depth, retries, dropped records and the last acknowledgement.

Management and PostgreSQL retain their independent persistent storage. Gateway replay and optional managed Content use separate bounded `emptyDir` volumes. Both Gateways use the same external TLS Redis endpoint, dedicated ACL identity and key prefix. Management enables managed Tier 2 receiving; workspace capture policy defaults to OFF.

The Gateway Service is a normal ClusterIP and the Deployment uses rolling updates. Restrict ingress during acceptance and maintenance. After deployment, check the actual Ready endpoints and worker distribution; readiness alone does not verify billing or capture.
