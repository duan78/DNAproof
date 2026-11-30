//! Codecs d'archivage : API commune aux schémas.
//!
//! Un fichier est d'abord enveloppé ([`crate::envelope`]) : compression, longueurs et empreinte
//! SHA-256. Le corps obtenu est réparti dans des oligos selon un schéma, et des oligos
//! « manifestes » ([`manifest`]) portent les paramètres nécessaires à la lecture. Le décodage ne
//! dépend d'aucune information extérieure aux séquences : ni en-tête FASTA, ni nom de fichier.
//!
//! Aucun fichier n'est rendu si son empreinte SHA-256 n'est pas vérifiée.

pub mod fountain;
pub mod goldman;
pub mod grass;
pub mod hedges;
pub mod ldpc;
pub mod lt;
pub mod manifest;
pub mod rng;
pub mod soliton;
pub mod strands;

use crate::checksum::sha256;
use crate::constraints::{DnaConstraints, DEFAULT_GC};
use crate::envelope::{self, Compression};
use crate::error::{DnaError, Result};
use std::cmp::Ordering;

/// Noms des schémas retirés, qui ne mettaient pas en œuvre ce que leur nom annonçait.
pub const RETIRED_SCHEMES: [&str; 3] = ["adaptive", "base3", "ultimate"];

/// Nombre minimal d'oligos manifestes dans une archive.
const MANIFEST_COPIES_MIN: usize = 12;
/// Nombre maximal d'oligos manifestes dans une archive.
const MANIFEST_COPIES_MAX: usize = 64;
/// Noms de tous les schémas, pour les messages d'erreur.
const SCHEME_NAMES: &str = "fountain, strands, goldman, grass, ldpc, hedges";
/// Parité des oligos manifestes d'une archive goldman ou ldpc (2 octets : 152 nt).
const TWO_BYTE_MANIFEST_PARITY: u8 = 2;

/// Schéma de codage du corps d'une archive.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Scheme {
    /// DNA Fountain (Erlich et Zielinski, 2017).
    Fountain,
    /// Brins codés, à deux niveaux de Reed-Solomon.
    Strands,
    /// Code de Huffman ternaire, sans base répétée, fenêtres recouvrantes (Goldman et al., 2013).
    Goldman,
    /// Reed-Solomon sur GF(47), un symbole par trimère (Grass et al., 2015).
    Grass,
    /// Code convolutif par brin, LDPC par bloc, décodage à décisions souples.
    Ldpc,
    /// Code à hachis par brin, décodé par recherche (Press et al., 2020) : le seul qui corrige
    /// les insertions et les suppressions.
    Hedges,
}

impl Scheme {
    /// Tous les schémas.
    pub const ALL: [Scheme; 6] = [
        Scheme::Fountain,
        Scheme::Strands,
        Scheme::Goldman,
        Scheme::Grass,
        Scheme::Ldpc,
        Scheme::Hedges,
    ];

    /// Nom utilisé en ligne de commande et dans l'API.
    pub fn name(self) -> &'static str {
        match self {
            Scheme::Fountain => "fountain",
            Scheme::Strands => "strands",
            Scheme::Goldman => "goldman",
            Scheme::Grass => "grass",
            Scheme::Ldpc => "ldpc",
            Scheme::Hedges => "hedges",
        }
    }

    /// Titre affichable.
    pub fn label(self) -> &'static str {
        match self {
            Scheme::Fountain => "DNA Fountain (Erlich et Zielinski, 2017)",
            Scheme::Strands => "Brins codés (Reed-Solomon interne et externe)",
            Scheme::Goldman => "Goldman et al., 2013 (code ternaire sans base répétée)",
            Scheme::Grass => "Grass et al., 2015 (Reed-Solomon sur GF(47), symboles en trimères)",
            Scheme::Ldpc => "Code convolutif et LDPC (décisions souples)",
            Scheme::Hedges => {
                "HEDGES (Press et al., 2020 : code à hachis, insertions et suppressions)"
            }
        }
    }

    /// Vrai si le schéma garantit, brin par brin, les bornes de GC des contraintes.
    ///
    /// Le schéma goldman ne le peut pas, pas plus que l'article : sa table de conversion est une
    /// bijection, sans marge de manœuvre.
    pub fn constrains_gc(self) -> bool {
        self != Scheme::Goldman
    }

    /// Retrouve un schéma par son nom. Les alias historiques sont acceptés.
    pub fn from_name(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "fountain" | "ez2017" | "erlich_zielinski_2017" | "dna_fountain" => {
                Some(Scheme::Fountain)
            }
            "strands" | "reed_solomon" | "rs" => Some(Scheme::Strands),
            "goldman" | "goldman2013" | "goldman_2013" => Some(Scheme::Goldman),
            "grass" | "grass2015" | "grass_2015" => Some(Scheme::Grass),
            "ldpc" | "viterbi" => Some(Scheme::Ldpc),
            "hedges" => Some(Scheme::Hedges),
            _ => None,
        }
    }
}

/// Retrouve un schéma par son nom, avec une erreur explicite sinon.
pub fn parse_scheme(name: &str) -> Result<Scheme> {
    let key = name.trim().to_ascii_lowercase();
    if RETIRED_SCHEMES.contains(&key.as_str()) {
        return Err(DnaError::UnsupportedFormat(format!(
            "le schéma « {} » a été retiré : il ne mettait pas en œuvre ce que son nom \
             annonçait. Schémas disponibles : {SCHEME_NAMES}.",
            name.trim()
        )));
    }
    Scheme::from_name(name).ok_or_else(|| {
        DnaError::InvalidConfig(format!(
            "schéma « {} » inconnu. Schémas disponibles : {SCHEME_NAMES}.",
            name.trim()
        ))
    })
}

/// Longueur des oligos d'un schéma avec les options par défaut, en nucléotides.
pub fn oligo_length(scheme: Scheme) -> usize {
    EncodeOptions::for_scheme(scheme).oligo_length()
}

/// Options d'encodage.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct EncodeOptions {
    pub scheme: Scheme,
    pub compression: Compression,
    /// Paramètres du schéma DNA Fountain. La redondance ne s'applique qu'à ce schéma.
    pub fountain: fountain::FountainParams,
    /// Paramètres du schéma goldman.
    pub goldman: goldman::GoldmanParams,
    /// Paramètres du schéma grass.
    pub grass: grass::GrassParams,
    /// Paramètres du schéma ldpc.
    pub ldpc: ldpc::LdpcParams,
    /// Paramètres du schéma hedges.
    pub hedges: hedges::HedgesParams,
    /// Contraintes biochimiques que doit respecter chaque oligo.
    pub constraints: DnaConstraints,
}

impl Default for EncodeOptions {
    fn default() -> Self {
        Self {
            scheme: Scheme::Fountain,
            compression: Compression::Auto,
            fountain: fountain::FountainParams::default(),
            goldman: goldman::GoldmanParams::default(),
            grass: grass::GrassParams::default(),
            ldpc: ldpc::LdpcParams::default(),
            hedges: hedges::HedgesParams::default(),
            constraints: DnaConstraints::default(),
        }
    }
}

impl EncodeOptions {
    /// Options pour un schéma donné, le reste par défaut.
    pub fn for_scheme(scheme: Scheme) -> Self {
        Self {
            scheme,
            ..Self::default()
        }
    }

    /// Longueur des oligos de données que ces options produisent, en nucléotides. Elle dépend de
    /// la parité des oligos DNA Fountain : 4 nucléotides de plus par octet.
    pub fn oligo_length(&self) -> usize {
        match self.scheme {
            Scheme::Fountain => self.fountain.oligo_len(),
            Scheme::Strands => strands::STRAND_LEN,
            Scheme::Goldman => goldman::STRAND_LEN,
            Scheme::Grass => grass::STRAND_LEN,
            Scheme::Ldpc => ldpc::STRAND_LEN,
            Scheme::Hedges => self.hedges.strand_len(),
        }
    }

    /// Vérifie la cohérence des options.
    pub fn validate(&self) -> Result<()> {
        self.constraints.validate()?;
        match self.scheme {
            Scheme::Fountain => self.fountain.validate(),
            Scheme::Strands => Ok(()),
            Scheme::Goldman => {
                self.goldman.validate()?;
                if !self.constraints.gc_is_default() && !self.constraints.gc_is_free() {
                    return Err(DnaError::InvalidConfig(
                        "le schéma goldman ne règle pas la teneur en GC de ses oligos (50 % en \
                         moyenne, comme dans l'article) : laisser les bornes de GC par défaut, \
                         ou les ouvrir de 0 à 1"
                            .to_string(),
                    ));
                }
                Ok(())
            }
            Scheme::Grass => {
                self.grass.validate()?;
                if self.constraints.max_homopolymer < 3 {
                    return Err(DnaError::InvalidConfig(
                        "le schéma grass garantit des suites d'au plus 3 bases (les trimères de \
                         l'article) : --max-homopolymer doit valoir 3 ou plus"
                            .to_string(),
                    ));
                }
                Ok(())
            }
            Scheme::Ldpc => self.ldpc.validate(),
            Scheme::Hedges => {
                self.hedges.validate()?;
                // Le code tient lui-même la part de GC de chaque oligo entre 45 % et 55 %, et
                // ses suites d'au plus 3 bases : il ne sait rien garantir de plus étroit.
                if self.constraints.gc_min > DEFAULT_GC.0 || self.constraints.gc_max < DEFAULT_GC.1
                {
                    return Err(DnaError::InvalidConfig(
                        "le schéma hedges tient la part de GC de ses oligos entre 45 % et 55 % : \
                         des bornes plus étroites sont refusées, élargissez-les"
                            .to_string(),
                    ));
                }
                if self.constraints.max_homopolymer < 3 {
                    return Err(DnaError::InvalidConfig(
                        "le schéma hedges garantit des suites d'au plus 3 bases : \
                         --max-homopolymer doit valoir 3 ou plus"
                            .to_string(),
                    ));
                }
                Ok(())
            }
        }
    }
}

/// Bilan d'un encodage.
#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct EncodeStats {
    pub scheme: Scheme,
    /// Longueur du fichier original.
    pub original_len: u64,
    /// Longueur de l'enveloppe, répartie dans les oligos.
    pub body_len: u64,
    pub compression: Compression,
    /// Blocs (DNA Fountain) ou brins de données (brins codés, goldman, grass, ldpc, hedges).
    pub units: u32,
    pub data_oligos: usize,
    pub manifest_copies: usize,
    /// Total de nucléotides, manifestes compris.
    pub nucleotides: u64,
    /// Bits du fichier original par nucléotide.
    pub bits_per_nucleotide: f64,
    /// Candidats essayés par le criblage : graines (DNA Fountain), nonces (brins codés), sels (ldpc).
    pub candidates_tried: u64,
    pub sha256: [u8; 32],
}

/// Archive encodée.
#[derive(Clone, Debug)]
pub struct Encoded {
    /// Oligos, manifestes en tête.
    pub oligos: Vec<Vec<u8>>,
    pub stats: EncodeStats,
}

/// Bilan d'un décodage.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize)]
pub struct DecodeStats {
    /// Lectures reçues.
    pub reads_total: usize,
    /// Lectures vides ou contenant autre chose que A, C, G, T.
    pub reads_invalid: usize,
    /// Lectures de données dont la longueur n'est pas celle d'un oligo du schéma.
    pub reads_bad_length: usize,
    /// Lectures dont le début est celui d'un oligo manifeste.
    pub manifest_candidates: usize,
    /// Lectures dont le manifeste a été lu et confirme le manifeste retenu.
    pub manifest_agreeing: usize,
    /// Lectures corrigées par le code interne.
    pub corrected: usize,
    /// Lectures irrécupérables par le code interne.
    pub uncorrectable: usize,
    /// Gouttes ou brins distincts utilisés.
    pub units_used: usize,
    /// Index écartés : lectures en désaccord sur un même oligo.
    pub contested: usize,
    /// Blocs réparés par le code externe (brins codés).
    pub blocks_repaired: usize,
    /// Brins restitués par le code externe (brins codés).
    pub strands_repaired: usize,
    /// Le premier passage a échoué au contrôle d'intégrité, et le second, sans les lectures
    /// corrigées par la parité, a réussi (DNA Fountain).
    pub retried_without_corrected_reads: bool,
}

/// Fichier reconstitué et vérifié.
#[derive(Clone, Debug)]
pub struct Decoded {
    pub data: Vec<u8>,
    pub scheme: Scheme,
    pub compression: Compression,
    pub sha256: [u8; 32],
    pub stats: DecodeStats,
}

/// Options de décodage.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DecodeOptions {
    /// Force un schéma ; par défaut, c'est le manifeste de l'archive qui le détermine.
    pub scheme: Option<Scheme>,
    /// Taille maximale du fichier restitué, en octets ; `None`, sans limite.
    ///
    /// La compression n'a pas de borne : un fichier de plusieurs giga-octets tient dans une
    /// archive de quelques oligos. Un serveur qui n'accepte que des fichiers d'une taille donne
    /// la borne ici, et l'archive est refusée avant le premier octet décompressé.
    pub max_output_bytes: Option<u64>,
}

/// Nombre d'oligos manifestes : un dixième des oligos de données, entre 12 et 64.
fn manifest_copies(data_oligos: usize) -> usize {
    (data_oligos / 10).clamp(MANIFEST_COPIES_MIN, MANIFEST_COPIES_MAX)
}

fn u64_len(len: usize) -> Result<u64> {
    u64::try_from(len).map_err(|_| DnaError::Encoding("fichier trop volumineux".to_string()))
}

/// Encode un fichier en oligos.
pub fn encode(data: &[u8], options: &EncodeOptions) -> Result<Encoded> {
    options.validate()?;
    let body = envelope::pack(data, options.compression)?;
    let compression = envelope::compression_of(&body)?;
    let body_len = u64_len(body.len())?;

    let (manifest, data_oligos, units, candidates_tried) = match options.scheme {
        Scheme::Fountain => {
            let params = options.fountain;
            let rs_parity = u8::try_from(params.rs_parity).map_err(|_| {
                DnaError::InvalidConfig(
                    "parité Reed-Solomon trop grande (255 octets maximum)".to_string(),
                )
            })?;
            let chunks = fountain::chunks_for(body.len()).ok_or_else(|| {
                DnaError::Encoding(
                    "fichier trop volumineux pour le format (137 Gio au maximum)".to_string(),
                )
            })?;
            let manifest = manifest::Manifest {
                scheme: manifest::SchemeId::Fountain,
                rs_parity,
                compression,
                body_len,
                chunks,
                c: params.effective_c(chunks) as f32,
                delta: params.delta as f32,
                file_id: 0,
            };
            let (oligos, stats) =
                fountain::encode(&body, &manifest, &params, &options.constraints)?;
            (manifest, oligos, stats.chunks, stats.seeds_tried)
        }
        Scheme::Strands => {
            let manifest = manifest::Manifest {
                scheme: manifest::SchemeId::Strands,
                rs_parity: strands::INNER_PARITY as u8,
                compression,
                body_len,
                chunks: 0,
                c: 0.0,
                delta: 0.0,
                file_id: 0,
            };
            let (oligos, stats) = strands::encode(&body, &options.constraints)?;
            (manifest, oligos, stats.data_strands, stats.nonces_tried)
        }
        Scheme::Goldman => {
            let (oligos, stats) = goldman::encode(&body, &options.goldman)?;
            let manifest = manifest::Manifest {
                scheme: manifest::SchemeId::Goldman,
                rs_parity: TWO_BYTE_MANIFEST_PARITY,
                compression,
                body_len,
                chunks: stats.segments,
                c: 0.0,
                delta: 0.0,
                file_id: options.goldman.file_id,
            };
            // Pas de criblage : la conversion des trits en bases est une bijection, sans
            // candidat de rechange.
            (manifest, oligos, stats.segments, 0)
        }
        Scheme::Grass => {
            let parity = u8::try_from(options.grass.parity)
                .map_err(|_| DnaError::InvalidConfig("parité interne trop grande".to_string()))?;
            let (oligos, stats) = grass::encode(&body, &options.grass, &options.constraints)?;
            // La parité du manifeste est celle des brins : l'oligo manifeste fait 4 nt de plus
            // par symbole de parité.
            let manifest = manifest::Manifest {
                scheme: manifest::SchemeId::Grass,
                rs_parity: parity,
                compression,
                body_len,
                chunks: 0,
                c: 0.0,
                delta: 0.0,
                file_id: 0,
            };
            (
                manifest,
                oligos,
                stats.data_strands as u32,
                stats.nonces_tried,
            )
        }
        Scheme::Ldpc => {
            // La parité, en pour cent, prend la place de l'identifiant de fichier ; les
            // oligos manifestes gardent deux octets de parité Reed-Solomon.
            let parity = u8::try_from(options.ldpc.parity)
                .map_err(|_| DnaError::InvalidConfig("parité LDPC trop grande".to_string()))?;
            let (oligos, stats) = ldpc::encode(&body, &options.ldpc, &options.constraints)?;
            let manifest = manifest::Manifest {
                scheme: manifest::SchemeId::Ldpc,
                rs_parity: TWO_BYTE_MANIFEST_PARITY,
                compression,
                body_len,
                chunks: 0,
                c: 0.0,
                delta: 0.0,
                file_id: parity,
            };
            (manifest, oligos, stats.data_strands, stats.salts_tried)
        }
        Scheme::Hedges => {
            let (oligos, stats) = hedges::encode(&body, &options.hedges)?;
            // Le rendement prend la place de l'identifiant de fichier.
            let manifest = manifest::Manifest {
                scheme: manifest::SchemeId::Hedges,
                rs_parity: 0,
                compression,
                body_len,
                chunks: 0,
                c: 0.0,
                delta: 0.0,
                file_id: options.hedges.rate.code(),
            };
            // Pas de criblage : les contraintes sont dans le code.
            (manifest, oligos, stats.data_strands, 0)
        }
    };

    let data_oligo_count = data_oligos.len();
    let copies = manifest_copies(data_oligo_count);
    let mut oligos = Vec::with_capacity(data_oligos.len() + copies);
    if manifest.scheme == manifest::SchemeId::Hedges {
        // L'oligo manifeste d'une archive hedges est codé par HEDGES derrière l'étiquette
        // HEDG : lui aussi traverse les insertions et les suppressions.
        for copy in 0..copies {
            oligos.push(hedges::manifest_oligo(&manifest, copy as u16));
        }
    } else {
        let rs = crate::rs::RsCode::new(usize::from(manifest.rs_parity))?;
        for copy in 0..copies {
            oligos.push(manifest::oligo(
                &manifest,
                &rs,
                &options.constraints,
                copy as u32 * 997,
            )?);
        }
    }
    oligos.extend(data_oligos);

    let nucleotides: u64 = oligos.iter().map(|oligo| oligo.len() as u64).sum();
    let bits_per_nucleotide = if nucleotides == 0 {
        0.0
    } else {
        u64_len(data.len())? as f64 * 8.0 / nucleotides as f64
    };
    Ok(Encoded {
        oligos,
        stats: EncodeStats {
            scheme: options.scheme,
            original_len: u64_len(data.len())?,
            body_len,
            compression,
            units,
            data_oligos: data_oligo_count,
            manifest_copies: copies,
            nucleotides,
            bits_per_nucleotide,
            candidates_tried,
            sha256: sha256(data),
        },
    })
}

/// Décode le corps d'une archive DNA Fountain.
///
/// Un premier passage utilise toutes les lectures valides. Si le corps ne passe pas le contrôle
/// d'intégrité de l'enveloppe, une lecture « corrigée » par la parité l'a probablement été à
/// tort : on réessaie sans aucune de ces lectures. L'empreinte finale reste l'arbitre.
fn decode_fountain_body(
    reads: &[Vec<u8>],
    manifest: &manifest::Manifest,
) -> Result<(Vec<u8>, fountain::DecodeStats, bool)> {
    let (body, first) = fountain::decode(reads, manifest, false)?;
    if envelope::inspect(&body).is_ok() {
        return Ok((body, first, false));
    }

    let second = fountain::decode(reads, manifest, true);
    let Ok((body, mut second)) = second else {
        return Err(DnaError::Integrity(
            "le corps reconstitué est incohérent, et les lectures reçues sans erreur ne \
             suffisent pas à le reconstruire : erreurs trop nombreuses, ou parité trop faible"
                .to_string(),
        ));
    };
    envelope::inspect(&body).map_err(|_| {
        DnaError::Integrity(
            "le corps reconstitué est incohérent, même sans les lectures corrigées : erreurs \
             trop nombreuses, ou archive altérée"
                .to_string(),
        )
    })?;
    // Le bilan du premier passage décrit toutes les lectures reçues.
    second.corrected = first.corrected;
    second.uncorrectable = first.uncorrectable;
    Ok((body, second, true))
}

/// Décode des lectures (séquences seules) en fichier vérifié.
pub fn decode<I, S>(reads: I, options: &DecodeOptions) -> Result<Decoded>
where
    I: IntoIterator<Item = S>,
    S: AsRef<[u8]>,
{
    // 1. Normalisation : majuscules et blancs tolérés ; tout autre caractère écarte la lecture.
    let mut normalized: Vec<Vec<u8>> = Vec::new();
    let mut stats = DecodeStats::default();
    for read in reads {
        stats.reads_total += 1;
        match crate::sequence::normalize(read.as_ref()) {
            Ok(sequence) if !sequence.is_empty() => normalized.push(sequence),
            _ => stats.reads_invalid += 1,
        }
    }

    // 2. Manifeste : il donne le schéma et les paramètres de l'archive.
    let (manifest, data_reads, manifest_stats) = manifest::find(normalized)?;
    stats.manifest_candidates = manifest_stats.candidates;
    stats.manifest_agreeing = manifest_stats.agreeing;
    let scheme = match manifest.scheme {
        manifest::SchemeId::Fountain => Scheme::Fountain,
        manifest::SchemeId::Strands => Scheme::Strands,
        manifest::SchemeId::Goldman => Scheme::Goldman,
        manifest::SchemeId::Grass => Scheme::Grass,
        manifest::SchemeId::Ldpc => Scheme::Ldpc,
        manifest::SchemeId::Hedges => Scheme::Hedges,
    };
    if options.scheme.is_some_and(|forced| forced != scheme) {
        return Err(DnaError::UnsupportedFormat(format!(
            "l'archive est au schéma « {} », pas « {} »",
            scheme.name(),
            options.scheme.map_or("-", Scheme::name)
        )));
    }

    // 3. Corps, selon le schéma.
    let body_len = usize::try_from(manifest.body_len)
        .map_err(|_| DnaError::UnsupportedFormat("longueur de corps aberrante".to_string()))?;
    let (body, reads_used) = match scheme {
        Scheme::Fountain => {
            let (body, inner, retried) = decode_fountain_body(&data_reads, &manifest)?;
            stats.corrected = inner.corrected;
            stats.uncorrectable = inner.uncorrectable;
            stats.units_used = inner.droplets;
            stats.contested = inner.contested;
            stats.retried_without_corrected_reads = retried;
            (body, inner.reads_used)
        }
        Scheme::Strands => {
            let (body, inner) = strands::decode(&data_reads, body_len)?;
            stats.corrected = inner.corrected;
            stats.uncorrectable = inner.uncorrectable;
            stats.units_used = inner.strands;
            stats.contested = inner.contested;
            stats.blocks_repaired = inner.blocks_repaired;
            stats.strands_repaired = inner.strands_repaired;
            (body, inner.reads_used)
        }
        Scheme::Goldman => {
            let layout = goldman::SegmentLayout::from_manifest(manifest.chunks, manifest.body_len)?;
            let (body, inner) = goldman::decode(&data_reads, &layout, manifest.file_id)?;
            stats.corrected = inner.corrected;
            stats.uncorrectable = inner.uncorrectable;
            stats.units_used = inner.segments;
            stats.contested = inner.contested;
            (body, inner.reads_used)
        }
        Scheme::Grass => {
            let (body, inner) =
                grass::decode(&data_reads, body_len, usize::from(manifest.rs_parity))?;
            stats.corrected = inner.corrected;
            stats.uncorrectable = inner.uncorrectable;
            stats.units_used = inner.strands;
            stats.contested = inner.contested;
            stats.blocks_repaired = inner.blocks_repaired;
            stats.strands_repaired = inner.strands_repaired;
            (body, inner.reads_used)
        }
        Scheme::Ldpc => {
            let parity = usize::from(manifest.file_id);
            ldpc::LdpcParams { parity }.validate().map_err(|error| {
                DnaError::UnsupportedFormat(format!("parité LDPC du manifeste invalide : {error}"))
            })?;
            let (body, inner) = ldpc::decode(&data_reads, body_len, parity)?;
            stats.corrected = inner.corrected;
            stats.uncorrectable = inner.uncorrectable;
            stats.units_used = inner.strands;
            stats.blocks_repaired = inner.blocks_repaired;
            stats.strands_repaired = inner.strands_repaired;
            (body, inner.reads_used)
        }
        Scheme::Hedges => {
            let rate = hedges::rate_of(&manifest).ok_or_else(|| {
                DnaError::UnsupportedFormat("rendement hedges du manifeste invalide".to_string())
            })?;
            let (body, inner) = hedges::decode(&data_reads, body_len, rate)?;
            stats.corrected = inner.corrected;
            stats.uncorrectable = inner.uncorrectable + inner.outvoted;
            stats.units_used = inner.strands;
            stats.contested = inner.contested;
            stats.blocks_repaired = inner.blocks_repaired;
            stats.strands_repaired = inner.strands_repaired;
            (body, inner.reads_used)
        }
    };
    stats.reads_bad_length = data_reads.len().saturating_sub(reads_used);

    // 4. Enveloppe : CRC, décompression, empreinte SHA-256.
    let data = envelope::unpack_with_limit(&body, options.max_output_bytes)?;
    let sha256 = sha256(&data);
    Ok(Decoded {
        data,
        scheme,
        compression: manifest.compression,
        sha256,
        stats,
    })
}

/// Lectures d'un même brin, ou d'une même goutte, qui votent entre plusieurs messages.
///
/// Le message de tête et ses voix tiennent en ligne, sans allocation ; un message rival n'en
/// demande qu'à sa première voix. Le décompte ne dépend pas de l'ordre des lectures.
pub(crate) struct Tally<T> {
    leader: Option<(T, usize)>,
    rivals: Vec<(T, usize)>,
}

impl<T> Default for Tally<T> {
    fn default() -> Self {
        Self {
            leader: None,
            rivals: Vec::new(),
        }
    }
}

impl<T: PartialEq> Tally<T> {
    /// Compte une lecture.
    pub(crate) fn vote(&mut self, message: T) {
        match &mut self.leader {
            None => self.leader = Some((message, 1)),
            Some((first, votes)) if *first == message => *votes += 1,
            Some(_) => match self.rivals.iter_mut().find(|(seen, _)| *seen == message) {
                Some((_, votes)) => *votes += 1,
                None => self.rivals.push((message, 1)),
            },
        }
    }

    /// Le message qui rassemble le plus de voix, et ce nombre, s'il est seul en tête.
    pub(crate) fn leader(&self) -> Option<(&T, usize)> {
        let (first, votes) = self.leader.as_ref()?;
        let (mut best, mut tied) = ((first, *votes), false);
        for (message, votes) in &self.rivals {
            match votes.cmp(&best.1) {
                Ordering::Greater => {
                    best = (message, *votes);
                    tied = false;
                }
                Ordering::Equal => tied = true,
                Ordering::Less => {}
            }
        }
        (!tied).then_some(best)
    }

    /// Les voix qui ne vont pas au message en tête ; `None` s'il n'y en a pas un seul.
    pub(crate) fn minority(&self) -> Option<usize> {
        let (_, ahead) = self.leader()?;
        let first = self.leader.as_ref().map_or(0, |(_, votes)| *votes);
        let rivals: usize = self.rivals.iter().map(|(_, votes)| votes).sum();
        Some(first + rivals - ahead)
    }

    /// Comme [`Tally::leader`], et livre le message en tête.
    pub(crate) fn into_leader(mut self) -> Option<(T, usize)> {
        let ahead = self.leader()?.1;
        if self
            .leader
            .as_ref()
            .is_some_and(|(_, votes)| *votes == ahead)
        {
            self.leader
        } else {
            let rank = self.rivals.iter().position(|(_, votes)| *votes == ahead)?;
            Some(self.rivals.swap_remove(rank))
        }
    }
}

/// L'erreur d'un décodage qui ne peut pas aboutir : moins d'unités reconnues que le manifeste
/// n'en exige. `found` et `needed` décrivent chacun un nombre et ce qu'il compte.
///
/// Les tableaux d'un schéma sont à la mesure du manifeste — des giga-octets pour un manifeste
/// forgé —, et ils ne se remplissent qu'avec ce que les lectures donnent. Un code externe ne
/// restitue que sa parité : sans une lecture par brin de données, l'archive est hors de portée,
/// et le décodage s'arrête ici, avant d'allouer.
pub(crate) fn too_few(found: impl std::fmt::Display, needed: impl std::fmt::Display) -> DnaError {
    DnaError::InsufficientData(format!(
        "{found} pour {needed} : archive trop incomplète, ou manifeste incohérent"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::checksum::hex;
    use crate::codec::fountain::FountainParams;
    use crate::rs::RsCode;
    use crate::sequence::{bytes_to_dna, dna_to_bytes};

    /// Tous les ordres d'arrivée possibles d'un multiset de lectures.
    fn orders(messages: &[i32]) -> Vec<Vec<i32>> {
        fn build(remaining: &[i32], prefix: &mut Vec<i32>, out: &mut Vec<Vec<i32>>) {
            if remaining.is_empty() {
                out.push(prefix.clone());
                return;
            }
            for (rank, &message) in remaining.iter().enumerate() {
                if remaining[..rank].contains(&message) {
                    continue;
                }
                let mut rest = remaining.to_vec();
                rest.swap_remove(rank);
                prefix.push(message);
                build(&rest, prefix, out);
                prefix.pop();
            }
        }
        let mut out = Vec::new();
        build(messages, &mut Vec::new(), &mut out);
        out
    }

    #[test]
    fn votes_are_counted_whatever_their_order() {
        // Régression : le premier message vu gardait la place, et tout autre lecture, même
        // minoritaire, faisait perdre le brin.
        type Case = (&'static [i32], Option<(i32, usize)>, Option<usize>);
        let cases: &[Case] = &[
            (&[0, 0, 1], Some((0, 2)), Some(1)),
            (&[1, 0, 0], Some((0, 2)), Some(1)),
            (&[0, 0, 0, 1, 2], Some((0, 3)), Some(2)),
            (&[0, 0, 1, 1, 2], None, None),
            (&[0, 1], None, None),
            (&[0, 1, 1], Some((1, 2)), Some(1)),
            (&[0, 1, 2], None, None),
            (&[0, 2, 2], Some((2, 2)), Some(1)),
        ];
        for (messages, outcome, minority) in cases {
            let permutations = orders(messages);
            assert!(!permutations.is_empty());
            for order in permutations {
                let mut tally = Tally::default();
                for &message in &order {
                    tally.vote(message);
                }
                assert_eq!(
                    tally.leader().map(|(&message, votes)| (message, votes)),
                    *outcome,
                    "ordre {order:?}"
                );
                assert_eq!(tally.minority(), *minority, "ordre {order:?}");
                assert_eq!(tally.into_leader(), *outcome, "ordre {order:?}");
            }
        }

        // Neuf voix contre une : le sens de l'affaire. La première lecture vue ne décide pas.
        for order in [
            vec![1, 0, 0, 0, 0, 0, 0, 0, 0, 0],
            vec![0, 0, 0, 0, 0, 0, 0, 0, 0, 1],
        ] {
            let mut tally = Tally::default();
            for &message in &order {
                tally.vote(message);
            }
            assert_eq!(tally.into_leader(), Some((0, 9)), "ordre {order:?}");
        }
    }

    #[test]
    fn minority_counts_the_votes_outside_the_leader() {
        let mut tally = Tally::default();
        assert_eq!(tally.minority(), None, "aucune voix");
        for read in [7, 7, 7, 9, 9] {
            tally.vote(read);
        }
        assert_eq!(tally.leader(), Some((&7, 3)));
        assert_eq!(tally.minority(), Some(2));
        tally.vote(9);
        assert_eq!(tally.leader(), None, "à égalité, personne");
        assert_eq!(tally.minority(), None);
        tally.vote(9);
        assert_eq!(tally.minority(), Some(3));
        assert_eq!(tally.into_leader(), Some((9, 4)));
    }

    fn pseudo_random(len: usize, seed: u64) -> Vec<u8> {
        let mut rng = rng::SeededRng::new(seed, 3);
        let mut out = vec![0u8; len];
        rng.fill_bytes(&mut out);
        out
    }

    #[test]
    fn decodes_from_bare_sequences_in_any_order_for_every_scheme() {
        for scheme in Scheme::ALL {
            let data = b"donnees a archiver, sans aucune information exterieure. ".repeat(400);
            let options = EncodeOptions::for_scheme(scheme);
            let encoded = encode(&data, &options).unwrap();
            assert_eq!(
                encoded.stats.data_oligos + encoded.stats.manifest_copies,
                encoded.oligos.len()
            );
            let constraints = DnaConstraints::default();
            let copies = encoded.stats.manifest_copies;
            // La parité d'un oligo manifeste suit celle du schéma.
            let manifest_parity = match scheme {
                Scheme::Fountain => options.fountain.rs_parity as u8,
                Scheme::Strands => strands::INNER_PARITY as u8,
                Scheme::Goldman => TWO_BYTE_MANIFEST_PARITY,
                Scheme::Grass => options.grass.parity as u8,
                Scheme::Ldpc => TWO_BYTE_MANIFEST_PARITY,
                // L'oligo manifeste du schéma hedges est codé par HEDGES, sans parité.
                Scheme::Hedges => 0,
            };
            for (rank, oligo) in encoded.oligos.iter().enumerate() {
                // Les manifestes sont en 2 bits par nucléotide, sauf celui du schéma hedges ;
                // les brins des deux schémas goldman et grass portent autre chose (un trit ou
                // un symbole de GF(47) par groupe).
                let expected = if rank < copies && scheme != Scheme::Hedges {
                    manifest::oligo_length(manifest_parity)
                } else {
                    oligo_length(scheme)
                };
                assert_eq!(oligo.len(), expected);
                // Le schéma goldman ne garantit pas le GC de ses brins (50 % en moyenne).
                if rank < copies || scheme.constrains_gc() {
                    constraints.check(oligo).unwrap();
                }
            }

            // Lectures nues, en ordre inverse, en minuscules, avec des blancs : uniquement des
            // séquences, aucun en-tête.
            let mut reads: Vec<Vec<u8>> = encoded.oligos.clone();
            reads.reverse();
            let reads: Vec<String> = reads
                .iter()
                .map(|oligo| {
                    String::from_utf8(oligo.to_vec())
                        .unwrap()
                        .to_lowercase()
                        .chars()
                        .collect::<Vec<_>>()
                        .chunks(60)
                        .map(|chunk| chunk.iter().collect::<String>())
                        .collect::<Vec<_>>()
                        .join("\n")
                })
                .collect();
            let decoded = decode(&reads, &DecodeOptions::default()).unwrap();
            assert_eq!(decoded.data, data, "{scheme:?}");
            assert_eq!(decoded.scheme, scheme);
            assert_eq!(hex(&decoded.sha256), hex(&sha256(&data)));
            assert_eq!(decoded.stats.reads_invalid, 0);
            assert_eq!(decoded.stats.reads_bad_length, 0);
        }
    }

    #[test]
    fn survives_down_to_one_manifest_copy() {
        let data = pseudo_random(10_000, 1);
        let encoded = encode(&data, &EncodeOptions::default()).unwrap();
        let copies = encoded.stats.manifest_copies;
        assert!(copies >= MANIFEST_COPIES_MIN);

        let reads: Vec<Vec<u8>> = encoded.oligos[copies - 1..].to_vec();
        assert_eq!(
            decode(&reads, &DecodeOptions::default()).unwrap().data,
            data
        );

        // Sans aucun manifeste : échec annoncé.
        let reads: Vec<Vec<u8>> = encoded.oligos[copies..].to_vec();
        let err = decode(&reads, &DecodeOptions::default()).unwrap_err();
        assert!(matches!(err, DnaError::UnsupportedFormat(_)), "{err}");
    }

    #[test]
    fn empty_file_and_invalid_reads_are_handled() {
        let encoded = encode(b"", &EncodeOptions::default()).unwrap();
        let decoded = decode(&encoded.oligos, &DecodeOptions::default()).unwrap();
        assert!(decoded.data.is_empty());

        let mut reads = encoded.oligos.clone();
        reads.push(b"ACGN".to_vec());
        reads.push(Vec::new());
        reads.push(b"acgt".to_vec());
        let decoded = decode(&reads, &DecodeOptions::default()).unwrap();
        assert!(decoded.data.is_empty());
        // Une lecture avec un N et une lecture vide.
        assert_eq!(decoded.stats.reads_invalid, 2);
        assert_eq!(decoded.stats.reads_bad_length, 1);

        assert!(decode(Vec::<Vec<u8>>::new(), &DecodeOptions::default()).is_err());
    }

    #[test]
    fn forced_scheme_must_match_the_archive() {
        let encoded = encode(b"abc", &EncodeOptions::default()).unwrap();
        let options = DecodeOptions {
            scheme: Some(Scheme::Strands),
            ..DecodeOptions::default()
        };
        assert!(matches!(
            decode(&encoded.oligos, &options),
            Err(DnaError::UnsupportedFormat(_))
        ));
        let options = DecodeOptions {
            scheme: Some(Scheme::Fountain),
            ..DecodeOptions::default()
        };
        assert!(decode(&encoded.oligos, &options).is_ok());
    }
    /// Une altération de deux octets de la charge utile que la parité « corrige » à tort.
    /// La lecture est renvoyée telle qu'elle arrive : parité invalide.
    fn false_correction(oligo: &[u8], rs: &RsCode) -> Option<Vec<u8>> {
        let block = dna_to_bytes(oligo).ok()?;
        for first in (fountain::SEED_LEN..block.len()).step_by(7) {
            for second in (first + 1..block.len()).step_by(5) {
                let mut damaged = block.clone();
                damaged[first] ^= 0x01;
                damaged[second] ^= 0x80;
                let mut corrected = damaged.clone();
                if rs.correct(&mut corrected).is_ok() && corrected != block {
                    let mut dna = Vec::new();
                    bytes_to_dna(&damaged, &mut dna);
                    return Some(dna);
                }
            }
        }
        None
    }

    #[test]
    fn a_falsely_corrected_read_is_set_aside_by_the_second_pass() {
        use crate::codec::lt::{LayoutSampler, DEFAULT_DELTA};
        use crate::codec::manifest::SchemeId;

        // Un corps de trois blocs (en-tête de 60 octets, 36 octets de données).
        let data = pseudo_random(36, 1);
        let body = envelope::pack(&data, Compression::None).unwrap();
        let chunks = fountain::chunks_for(body.len()).unwrap();
        assert_eq!(chunks, 3);
        let params = FountainParams::default();
        let manifest = manifest::Manifest {
            scheme: SchemeId::Fountain,
            rs_parity: fountain::DEFAULT_RS_PARITY as u8,
            compression: Compression::None,
            body_len: body.len() as u64,
            chunks,
            c: params.effective_c(chunks) as f32,
            delta: DEFAULT_DELTA as f32,
            file_id: 0,
        };
        let rs = RsCode::new(fountain::DEFAULT_RS_PARITY).unwrap();

        // Quatre gouttes suffisent : {0}, {1,2}, {2}, {1}. Les gouttes sont imposées par la
        // graine ; on cherche des graines croissantes dans cet ordre, de sorte que la goutte
        // {1,2} soit déjà en attente quand {2} résout le bloc 2, et avant que {1} n'arrive.
        let mut sampler =
            LayoutSampler::new(chunks, f64::from(manifest.c), f64::from(manifest.delta)).unwrap();
        let mut indices = Vec::new();
        let mut wanted: Vec<Vec<u32>> = vec![vec![1, 2], vec![2], vec![1]];
        let mut seeds: Vec<u32> = Vec::new();
        for seed in 0..100_000u32 {
            sampler.layout(seed, &mut indices);
            if indices == wanted[0] {
                seeds.push(seed);
                wanted.remove(0);
                if wanted.is_empty() {
                    break;
                }
            }
        }
        assert_eq!(wanted.len(), 0, "graines trouvées: {seeds:?}");
        // Et une goutte {0}, de préférence hors de cet intervalle.
        let zero = (0..100_000u32)
            .find(|&seed| {
                let mut probe =
                    LayoutSampler::new(chunks, f64::from(manifest.c), DEFAULT_DELTA).unwrap();
                probe.layout(seed, &mut indices);
                !seeds.contains(&seed) && indices == [0]
            })
            .expect("une graine {0}");
        let chunk =
            |index: usize| body[index * fountain::CHUNK_LEN..][..fountain::CHUNK_LEN].to_vec();
        let mut mixed = chunk(1);
        for (slot, &byte) in mixed.iter_mut().zip(chunk(2).iter()) {
            *slot ^= byte;
        }
        let oligo =
            |seed: u32, payload: &[u8]| fountain::oligo_for_droplet(seed, payload, &rs).unwrap();
        let mixed = oligo(seeds[0], &mixed);
        let last = oligo(seeds[1], &chunk(2));
        let middle = oligo(seeds[2], &chunk(1));
        let first = oligo(zero, &chunk(0));
        let poisoned = false_correction(&mixed, &rs).expect("une fausse correction doit exister");

        // Sans altération : un seul passage.
        let reads = vec![first.clone(), mixed.clone(), last.clone(), middle.clone()];
        let (recovered, _, retried) = decode_fountain_body(&reads, &manifest).unwrap();
        assert_eq!(recovered, body);
        assert!(!retried);

        // La goutte {1,2} falsifiée empoisonne le premier passage : elle résout le bloc 1 à
        // tort avant l'arrivée de {1}. Le second l'écarte, {1} prend le relais.
        let reads = vec![first, poisoned.clone(), last, middle];
        let (recovered, _, retried) = decode_fountain_body(&reads, &manifest).unwrap();
        assert_eq!(recovered, body);
        assert!(retried);

        // Sans la goutte {1} de secours : le second passage ne peut rien, l'échec est annoncé.
        let reads = vec![oligo(zero, &chunk(0)), poisoned, oligo(seeds[1], &chunk(2))];
        let err = decode_fountain_body(&reads, &manifest).unwrap_err();
        assert!(matches!(err, DnaError::Integrity(_)), "{err}");
    }

    #[test]
    fn scheme_names_and_retired_schemes() {
        for scheme in Scheme::ALL {
            assert_eq!(Scheme::from_name(scheme.name()), Some(scheme));
            assert_eq!(parse_scheme(scheme.name()).unwrap(), scheme);
        }
        assert_eq!(Scheme::from_name("EZ2017"), Some(Scheme::Fountain));
        assert_eq!(Scheme::from_name("rs"), Some(Scheme::Strands));
        assert_eq!(Scheme::from_name("Goldman2013"), Some(Scheme::Goldman));
        assert_eq!(parse_scheme("goldman_2013").unwrap(), Scheme::Goldman);
        assert_eq!(Scheme::from_name("Grass2015"), Some(Scheme::Grass));
        assert!(Scheme::from_name("ultimate").is_none());
        for retired in RETIRED_SCHEMES {
            let err = parse_scheme(retired).unwrap_err();
            assert!(matches!(err, DnaError::UnsupportedFormat(_)));
            assert!(err.to_string().contains(SCHEME_NAMES), "{err}");
        }
        let err = parse_scheme("choucroute").unwrap_err();
        assert!(matches!(err, DnaError::InvalidConfig(_)));
        assert!(err.to_string().contains(SCHEME_NAMES), "{err}");
        for scheme in Scheme::ALL {
            assert!(scheme.constrains_gc() == (scheme != Scheme::Goldman));
        }
    }

    #[test]
    fn manifest_copies_scale_with_the_archive() {
        assert_eq!(manifest_copies(0), MANIFEST_COPIES_MIN);
        assert_eq!(manifest_copies(2_000), MANIFEST_COPIES_MAX);
        assert_eq!(manifest_copies(200), 20);
    }

    #[test]
    fn the_restored_file_respects_the_size_limit() {
        let data = pseudo_random(10_000, 7);
        let archive = encode(&data, &EncodeOptions::default()).unwrap();
        let refused = DecodeOptions {
            max_output_bytes: Some(9_999),
            ..DecodeOptions::default()
        };
        let err = decode(&archive.oligos, &refused).unwrap_err();
        assert!(matches!(err, DnaError::UnsupportedFormat(_)), "{err}");
        assert!(err.to_string().contains("10000"), "{err}");
        let accepted = DecodeOptions {
            max_output_bytes: Some(10_000),
            ..DecodeOptions::default()
        };
        assert_eq!(decode(&archive.oligos, &accepted).unwrap().data, data);
    }

    #[test]
    fn a_forged_manifest_announcing_a_huge_archive_is_refused_up_front() {
        use crate::codec::manifest::SchemeId;
        use crate::hedges::Rate;

        // Régression : un manifeste valide, au CRC exact, annonçait une archive de plusieurs
        // centaines de méga-octets pour une poignée de lectures. Chaque schéma allouait ses
        // tableaux à la mesure du manifeste — jusqu'à l'épuisement de la mémoire du serveur.
        let mib = 1024 * 1024u64;
        let forged: [(Scheme, manifest::Manifest); 6] = [
            (
                Scheme::Fountain,
                manifest::Manifest {
                    scheme: SchemeId::Fountain,
                    rs_parity: fountain::DEFAULT_RS_PARITY as u8,
                    compression: Compression::Zstd,
                    body_len: 64_000_000_000,
                    chunks: 2_000_000_000,
                    c: 0.1,
                    delta: 0.05,
                    file_id: 0,
                },
            ),
            (
                Scheme::Strands,
                manifest::Manifest {
                    scheme: SchemeId::Strands,
                    rs_parity: strands::INNER_PARITY as u8,
                    compression: Compression::Zstd,
                    body_len: 400 * mib,
                    chunks: 0,
                    c: 0.0,
                    delta: 0.0,
                    file_id: 0,
                },
            ),
            (
                Scheme::Goldman,
                manifest::Manifest {
                    scheme: SchemeId::Goldman,
                    rs_parity: TWO_BYTE_MANIFEST_PARITY,
                    compression: Compression::Zstd,
                    body_len: 1_000_000,
                    chunks: 500_000,
                    c: 0.0,
                    delta: 0.0,
                    file_id: 0,
                },
            ),
            (
                Scheme::Grass,
                manifest::Manifest {
                    scheme: SchemeId::Grass,
                    rs_parity: grass::DEFAULT_PARITY as u8,
                    compression: Compression::Zstd,
                    body_len: 40 * mib,
                    chunks: 0,
                    c: 0.0,
                    delta: 0.0,
                    file_id: 0,
                },
            ),
            (
                Scheme::Ldpc,
                manifest::Manifest {
                    scheme: SchemeId::Ldpc,
                    rs_parity: TWO_BYTE_MANIFEST_PARITY,
                    compression: Compression::Zstd,
                    body_len: 50 * mib,
                    chunks: 0,
                    c: 0.0,
                    delta: 0.0,
                    file_id: ldpc::DEFAULT_PARITY as u8,
                },
            ),
            (
                Scheme::Hedges,
                manifest::Manifest {
                    scheme: SchemeId::Hedges,
                    rs_parity: 0,
                    compression: Compression::Zstd,
                    body_len: 4 * mib,
                    chunks: 0,
                    c: 0.0,
                    delta: 0.0,
                    file_id: Rate::HALF.code(),
                },
            ),
        ];
        for (scheme, forged) in forged {
            let options = EncodeOptions::for_scheme(scheme);
            let archive = encode(b"une poignee de lectures", &options).unwrap();
            let copies = archive.stats.manifest_copies;
            let mut reads: Vec<Vec<u8>> = Vec::new();
            if scheme == Scheme::Hedges {
                for copy in 0..copies {
                    reads.push(hedges::manifest_oligo(&forged, copy as u16));
                }
            } else {
                let rs = RsCode::new(usize::from(forged.rs_parity)).unwrap();
                for copy in 0..copies {
                    reads.push(
                        manifest::oligo(&forged, &rs, &options.constraints, copy as u32 * 997)
                            .unwrap(),
                    );
                }
            }
            reads.extend(archive.oligos[copies..].iter().cloned());

            let err = decode(&reads, &DecodeOptions::default()).unwrap_err();
            assert!(
                matches!(err, DnaError::InsufficientData(_)),
                "{}: {err}",
                scheme.name()
            );
            assert!(
                err.to_string().contains("manifeste incohérent"),
                "{}: {err}",
                scheme.name()
            );
        }
    }

    #[test]
    fn options_are_validated() {
        let mut options = EncodeOptions::default();
        options.fountain.redundancy = 0.2;
        assert!(encode(b"x", &options).is_err());
        options = EncodeOptions::default();
        options.constraints.max_homopolymer = 0;
        assert!(encode(b"x", &options).is_err());
        options = EncodeOptions::for_scheme(Scheme::Strands);
        options.fountain.redundancy = 0.2; // sans effet pour ce schéma
        assert!(encode(b"x", &options).is_ok());
        // Le schéma goldman n'a pas de prise sur le GC : des bornes particulières sont refusées,
        // les bornes par défaut ou ouvertes sont admises.
        options = EncodeOptions::for_scheme(Scheme::Goldman);
        assert!(encode(b"x", &options).is_ok());
        options.constraints = DnaConstraints::new(0.40, 0.60, 3);
        assert!(matches!(
            encode(b"x", &options),
            Err(DnaError::InvalidConfig(_))
        ));
        options.constraints = DnaConstraints::new(0.0, 1.0, 3);
        assert!(encode(b"x", &options).is_ok());
        options.goldman.file_id = 9;
        assert!(matches!(
            encode(b"x", &options),
            Err(DnaError::InvalidConfig(_))
        ));
        // Le schéma grass garantit des suites d'au plus 3 bases : pas moins.
        options = EncodeOptions::for_scheme(Scheme::Grass);
        assert!(encode(b"x", &options).is_ok());
        options.constraints.max_homopolymer = 2;
        assert!(matches!(
            encode(b"x", &options),
            Err(DnaError::InvalidConfig(_))
        ));
        options.constraints.max_homopolymer = 3;
        options.grass.parity = 1;
        assert!(matches!(
            encode(b"x", &options),
            Err(DnaError::InvalidConfig(_))
        ));
        options.grass.parity = 30;
        assert!(encode(b"x", &options).is_ok());
        // Le schéma hedges garantit 45 % à 55 % de GC et des suites d'au plus 3 bases : des
        // contraintes plus étroites sont refusées, des contraintes plus larges admises.
        options = EncodeOptions::for_scheme(Scheme::Hedges);
        assert!(encode(b"x", &options).is_ok());
        options.constraints = DnaConstraints::new(0.40, 0.60, 3);
        assert!(encode(b"x", &options).is_ok());
        options.constraints = DnaConstraints::new(0.48, 0.55, 3);
        assert!(matches!(
            encode(b"x", &options),
            Err(DnaError::InvalidConfig(_))
        ));
        options.constraints = DnaConstraints::new(0.40, 0.60, 2);
        assert!(matches!(
            encode(b"x", &options),
            Err(DnaError::InvalidConfig(_))
        ));
    }

    /// Abîme une archive goldman par des substitutions tirées au hasard dans chaque lecture.
    fn damaged_goldman_reads(archive: &Encoded, rate: f64, seed: u64) -> Vec<Vec<u8>> {
        let mut rng = rng::SeededRng::new(seed, 19);
        archive
            .oligos
            .iter()
            .map(|oligo| {
                oligo
                    .iter()
                    .map(|&base| {
                        if rng.next_f64() < rate {
                            crate::sequence::BASES[rng.below(4) as usize]
                        } else {
                            base
                        }
                    })
                    .collect()
            })
            .collect()
    }

    #[test]
    fn a_damaged_goldman_archive_never_yields_a_false_file() {
        let data = pseudo_random(3_000, 23);
        let options = EncodeOptions::for_scheme(Scheme::Goldman);
        let archive = encode(&data, &options).unwrap();
        assert_eq!(archive.stats.units, archive.stats.data_oligos as u32);
        // À couverture 1, chaque base du message a quatre lectures : le vote traverse 0,1 % de
        // substitutions par base. Au-delà, les lectures dont l'index est atteint sont perdues,
        // et une égalité peut rester : l'échec est annoncé, jamais un fichier faux.
        let recovered = (0..20u64)
            .filter(|&seed| {
                decode(
                    damaged_goldman_reads(&archive, 0.001, seed),
                    &DecodeOptions::default(),
                )
                .is_ok()
            })
            .count();
        assert!(recovered >= 18, "{recovered} récupérations sur 20");

        for rate in [0.002, 0.005, 0.01, 0.03, 0.08] {
            let mut failures = Vec::new();
            for seed in 0..20u64 {
                let reads = damaged_goldman_reads(&archive, rate, seed);
                match decode(&reads, &DecodeOptions::default()) {
                    // L'empreinte SHA-256 de l'enveloppe ne laisse rien passer d'autre.
                    Ok(decoded) => assert_eq!(decoded.data, data, "taux {rate}, graine {seed}"),
                    Err(DnaError::InsufficientData(_)) | Err(DnaError::Integrity(_)) => {
                        failures.push(seed)
                    }
                    // À ce taux, les manifestes eux-mêmes deviennent illisibles.
                    Err(error @ DnaError::UnsupportedFormat(_)) if rate >= 0.08 => {
                        assert!(error.to_string().contains("manifeste"), "{error}");
                        failures.push(seed);
                    }
                    Err(error) => panic!("taux {rate}, graine {seed} : {error}"),
                }
            }
            if rate >= 0.01 {
                assert!(!failures.is_empty(), "taux {rate} : aucun échec annoncé");
            }
        }
    }
}
