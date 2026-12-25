# The `geo:overviews` format

tylertoo's overview files follow the `geo:overviews` specification:
a GeoParquet 1.1 file that stores each feature once, with its source
geometry and a generalized geometry for each zoom. The full specification is
rendered below from its canonical source,
[`context/OVERVIEWS_SPEC.md`](https://github.com/geoparquet-io/tylertoo/blob/main/context/OVERVIEWS_SPEC.md)
in the tylertoo repository, so this page and the repository file can't
drift apart.

!!! warning "Draft specification"

    `geo:overviews` is a **draft** and remains at format version 0.x.
    Its version is independent of the tylertoo release version. A reader of
    0.3 refuses files of version 0.2 and older. It reads later 0.x files and
    ignores fields it does not recognize.

!!! info "Status"

    - **Spec**: draft, version 0.3.0.
    - **Implementation**: tylertoo writes spec version 0.3.0 and checks files
      against it with its `validate` subcommand.
    - **Standardization**: submission to the official GeoParquet
      process
      ([opengeospatial/geoparquet](https://github.com/opengeospatial/geoparquet))
      is pending — no submission has been filed yet. The remaining
      steps are tracked in
      [#701](https://github.com/geoparquet-io/tylertoo/issues/701).

---

--8<-- "context/OVERVIEWS_SPEC.md"
