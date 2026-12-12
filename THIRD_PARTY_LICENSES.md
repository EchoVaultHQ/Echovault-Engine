# Third-party licences

Record every runtime dependency added to the engine here, with its licence,
**before** merging the change that adds it. GPL/LGPL code needs a decision
first (see `docs/PLAN.md`, "Licence rules").

| Crate | Version | Licence | Used for |
| --- | --- | --- | --- |
| serde, serde_json | 1.x | MIT OR Apache-2.0 | Protocol (de)serialisation |

Planned (add when introduced): symphonia (MPL-2.0), cpal (Apache-2.0),
rubato (MIT), rtrb (MIT OR Apache-2.0).
