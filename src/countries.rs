use std::fmt;
use std::hash::{Hash, Hasher};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CountryCode([u8; 2]);

impl CountryCode {
    pub const fn new(bytes: [u8; 2]) -> Self {
        assert!(
            bytes[0].is_ascii_uppercase() && bytes[1].is_ascii_uppercase(),
            "CountryCode must be two uppercase ASCII letters"
        );
        Self(bytes)
    }

    pub fn as_str(&self) -> &str {
        std::str::from_utf8(&self.0).expect("CountryCode is valid ASCII")
    }
}

impl fmt::Display for CountryCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl AsRef<str> for CountryCode {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl PartialEq<str> for CountryCode {
    fn eq(&self, other: &str) -> bool {
        self.as_str() == other
    }
}

impl PartialEq<&str> for CountryCode {
    fn eq(&self, other: &&str) -> bool {
        self.as_str() == *other
    }
}

#[derive(Debug, Clone, Copy)]
pub struct LinkTo {
    pub code: CountryCode,
    pub distance: f32,
}

#[derive(Debug, Clone, Copy)]
#[allow(dead_code)] // name is reference metadata verified in tests
pub struct Country {
    pub code: CountryCode,
    pub name: &'static str,
    pub links: &'static [LinkTo],
}

impl PartialEq for Country {
    fn eq(&self, other: &Self) -> bool {
        self.code == other.code
    }
}

impl Hash for Country {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.code.hash(state);
    }
}

impl Eq for Country {}

include!(concat!(env!("OUT_DIR"), "/countries_data.rs"));

impl Country {
    pub fn from_str(s: &str) -> Option<&'static Country> {
        let lowered = s.to_lowercase();
        COUNTRY_LOOKUP
            .binary_search_by_key(&lowered.as_str(), |&(k, _)| k)
            .ok()
            .map(|i| &COUNTRIES[COUNTRY_LOOKUP[i].1])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn test_country_code_newtype() {
        let us = CountryCode::new(*b"US");
        let de = CountryCode::new(*b"DE");

        assert_eq!(us.as_str(), "US");
        assert_eq!(us.as_ref(), "US");
        assert_eq!(format!("{us}"), "US");
        assert_eq!(us, "US");
        assert_eq!(us, *"US");
        assert_ne!(us, "DE");
        assert!(de < us);

        let mut set = HashSet::new();
        assert!(set.insert(us));
        assert!(!set.insert(CountryCode::new(*b"US")));
        assert!(set.contains(&us));
        assert!(!set.contains(&de));

        assert_eq!(std::mem::size_of::<CountryCode>(), 2);
        assert_eq!(std::mem::size_of::<LinkTo>(), 8);
        #[cfg(target_pointer_width = "64")]
        assert_eq!(std::mem::size_of::<Country>(), 40);
        #[cfg(target_pointer_width = "32")]
        assert_eq!(std::mem::size_of::<Country>(), 20);
    }

    #[test]
    fn test_country_lookup() {
        let us = Country::from_str("US").expect("US should exist");
        assert_eq!(us.code, "US");
        assert_eq!(us.name, "United States");

        let de = Country::from_str("germany").expect("germany should exist");
        assert_eq!(de.code, "DE");

        let ua = Country::from_str("ua").expect("ua should exist");
        assert_eq!(ua.code, "UA");
        assert_eq!(ua.name, "Ukraine");

        assert!(Country::from_str("nonexistent").is_none());
    }

    #[test]
    fn test_aliases_and_unicode_case_folding() {
        assert_eq!(Country::from_str("GB").map(|c| c.code.as_str()), Some("UK"));
        assert_eq!(
            Country::from_str("Bosnia-Herzegovina").map(|c| c.code.as_str()),
            Some("BA")
        );
        assert_eq!(
            Country::from_str("virgin islands (u.s.)").map(|c| c.code.as_str()),
            Some("VI")
        );

        assert_eq!(
            Country::from_str("Curaçao").map(|c| c.code.as_str()),
            Some("CW")
        );
        assert_eq!(
            Country::from_str("CURAÇAO").map(|c| c.code.as_str()),
            Some("CW")
        );
        assert_eq!(
            Country::from_str("Côte d'Ivoire").map(|c| c.code.as_str()),
            Some("CI")
        );
        assert_eq!(
            Country::from_str("côte d'ivoire").map(|c| c.code.as_str()),
            Some("CI")
        );
        assert_eq!(
            Country::from_str("RÉUNION").map(|c| c.code.as_str()),
            Some("RE")
        );
        assert_eq!(
            Country::from_str("SAINT BARTHÉLEMY").map(|c| c.code.as_str()),
            Some("BL")
        );
    }

    #[test]
    fn test_country_table_invariants() {
        assert!(!COUNTRIES.is_empty());
        assert!(!COUNTRY_LOOKUP.is_empty());

        for pair in COUNTRY_LOOKUP.windows(2) {
            assert!(
                pair[0].0 < pair[1].0,
                "COUNTRY_LOOKUP is not strictly sorted: {:?} >= {:?}",
                pair[0].0,
                pair[1].0
            );
        }
        for &(_, index) in COUNTRY_LOOKUP {
            assert!(index < COUNTRIES.len());
        }

        for country in COUNTRIES {
            assert_eq!(Country::from_str(country.code.as_str()), Some(country));
            assert_eq!(Country::from_str(country.name), Some(country));
            for link in country.links {
                assert!(
                    Country::from_str(link.code.as_str()).is_some(),
                    "unresolved link target {} from {}",
                    link.code,
                    country.code
                );
            }
        }
    }

    #[derive(serde::Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
    enum JsonLinkType {
        Terrestrial,
        Submarine,
    }

    #[derive(serde::Deserialize)]
    struct JsonLink {
        code: String,
        distance: f64,
        link_type: JsonLinkType,
    }

    #[derive(serde::Deserialize)]
    struct JsonCountry {
        code: String,
        cable_connections_number: u16,
        links: Vec<JsonLink>,
    }

    fn load_countries_json() -> Vec<JsonCountry> {
        serde_json::from_str(include_str!("countries.json"))
            .expect("src/countries.json must parse")
    }

    #[test]
    fn test_compiled_links_match_countries_json() {
        let json_countries = load_countries_json();
        assert_eq!(
            COUNTRIES.len(),
            json_countries.len(),
            "compiled COUNTRIES length must match countries.json"
        );

        for (compiled, raw) in COUNTRIES.iter().zip(&json_countries) {
            assert_eq!(compiled.code.as_str(), raw.code);
            let compiled_links: Vec<(&str, u32)> = compiled
                .links
                .iter()
                .map(|l| (l.code.as_str(), l.distance.to_bits()))
                .collect();
            let raw_links: Vec<(&str, u32)> = raw
                .links
                .iter()
                .map(|l| (l.code.as_str(), (l.distance as f32).to_bits()))
                .collect();
            assert_eq!(
                compiled_links, raw_links,
                "compiled links for {} diverged from countries.json",
                compiled.code
            );
        }
    }

    #[test]
    fn test_submarine_links_are_symmetric() {
        let json_countries = load_countries_json();
        let by_code: std::collections::HashMap<&str, &JsonCountry> = json_countries
            .iter()
            .map(|c| (c.code.as_str(), c))
            .collect();

        for country in &json_countries {
            for link in country
                .links
                .iter()
                .filter(|l| l.link_type == JsonLinkType::Submarine)
            {
                let neighbor = by_code[link.code.as_str()];
                assert!(
                    neighbor
                        .links
                        .iter()
                        .any(|rev| rev.code == country.code && rev.link_type == JsonLinkType::Submarine),
                    "asymmetric submarine link {} -> {}",
                    country.code,
                    link.code
                );
            }
        }
    }

    #[test]
    fn test_va_and_sc_submarine_cleanup() {
        let json_countries = load_countries_json();
        let va = json_countries
            .iter()
            .find(|c| c.code == "VA")
            .expect("VA should exist in countries.json");
        assert_eq!(va.cable_connections_number, 0);
        assert!(
            va.links
                .iter()
                .all(|l| l.link_type != JsonLinkType::Submarine),
            "VA is landlocked and must have no submarine links"
        );
        assert!(
            va.links
                .iter()
                .any(|l| l.code == "IT" && l.link_type == JsonLinkType::Terrestrial),
            "VA should retain Eurasia terrestrial links"
        );

        let sc = json_countries
            .iter()
            .find(|c| c.code == "SC")
            .expect("SC should exist in countries.json");
        let sc_subs: HashSet<&str> = sc
            .links
            .iter()
            .filter(|l| l.link_type == JsonLinkType::Submarine)
            .map(|l| l.code.as_str())
            .collect();
        assert!(!sc_subs.contains("US"));
        assert!(!sc_subs.contains("VA"));
        for expected in ["SO", "KE", "TZ", "EG", "DJ", "PK", "FR", "CY"] {
            assert!(
                sc_subs.contains(expected),
                "SC should retain Indian Ocean submarine link to {expected}"
            );
        }
    }
}
