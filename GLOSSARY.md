# Gluco Hub

Gluco Hub polls configured glucose measurement sources and republishes their readings to Nightscout and MQTT. This glossary fixes the vocabulary for the two identities every reading carries and for the history each one belongs to.

## Language

**Source**:
One configured upstream account that this service polls, identified by `SourceId` and owning its own history. Each source is a separate stream of readings, even when two of them follow the same person.
_Avoid_: feed, upstream, connector, account

**Patient**:
The person a reading describes, identified by `PatientId` as the upstream source reports it. A patient is metadata on a reading, never a grouping key across sources.
_Avoid_: user, subject, profile, client

**Reading**:
One normalised glucose measurement, carrying its patient, its source, a timestamp, a value and a trend.
_Avoid_: sample, measurement, datapoint, entry

**Stream**:
The ordered history of readings produced by one source. A stream is the unit of identity, deduplication and publication.
_Avoid_: series, timeline, channel
