//! Country, region and city of an address, from a local database file in
//! MaxMind's `.mmdb` format (GeoLite2 City, DB-IP City Lite and the like).
//! Nothing is sent anywhere: the lookup is a read of that file in memory.

use maxminddb::{geoip2, Reader};
use std::{net::IpAddr, path::Path};

pub struct Geo {
    reader: Reader<Vec<u8>>,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Place {
    /// ISO 3166-1 alpha-2, e.g. `MX`.
    pub country: String,
    /// ISO 3166-2 subdivision code without the country (`PUE`) when the
    /// database has it, otherwise the subdivision's English name.
    pub region: String,
    pub city: String,
}

impl Geo {
    pub fn open(path: &Path) -> Result<Self, String> {
        Reader::open_readfile(path).map(|reader| Self { reader }).map_err(|e| format!("cannot open geo database {}: {e}", path.display()))
    }

    /// None when the address is not valid, is private, or is not in the file.
    pub fn locate(&self, address: &str) -> Option<Place> {
        let ip: IpAddr = address.trim().parse().ok()?;
        let found = self.reader.lookup(ip).ok()?;
        let record: geoip2::City = found.decode().ok()??;
        let place = Place {
            country: record.country.iso_code.unwrap_or("").to_string(),
            // The code when the file has it (GeoLite2), else the name (DB-IP Lite).
            region: record.subdivisions.first().and_then(|s| s.iso_code.or(s.names.english)).unwrap_or("").to_string(),
            city: record.city.names.english.unwrap_or("").to_string(),
        };
        (place != Place::default()).then_some(place)
    }
}
