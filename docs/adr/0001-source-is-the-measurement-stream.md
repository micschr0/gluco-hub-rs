# Source is the measurement stream

Every reading carries two identities — the source that produced it and the patient it describes — and two accounts following the same person deliver identical readings. We decided that the measurement stream is the source, not the patient: each configured source is its own stream with its own history, the patient is metadata on a reading rather than a grouping key, and Home Assistant keeps one device per source. We also decided that Nightscout receives each measurement once per patient and timestamp, so two sources following the same patient create no duplicate entries. Source-as-stream keeps redundant feeds visible instead of collapsing them, and one failing or misreporting account cannot mask another.

## Consequences

- The reading cache holds a single global slot keyed by timestamp (`gluco-hub-core/src/cache.rs`); it must become one slot per stream.
- Shared MQTT mode publishes every source to one topic and one Home Assistant discovery device, so distinct per-source histories need the per-source mode.
- Nightscout is one shared destination whose entries carry no source, so duplicate suppression by patient and timestamp is required.

## Considered Options

- **Patient as the stream** — rejected: redundant feeds would disappear and one bad account would mask another.
- **One device per patient with one entity per source** — rejected: more UI surface for the same result.
