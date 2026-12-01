//! `adn demux` : sépare les lectures d'un séquenceur par échantillon, puis coupe les adaptateurs.
//!
//! Une paire de lectures est rangée d'après ses lectures d'index : à une erreur près par index,
//! dans les deux sens de lecture. Une paire équidistante de deux échantillons reste sans réponse,
//! jamais à moitié rangée. Les lectures rangées sont coupées des adaptateurs, la lecture 2
//! remise dans le sens de l'insert : chaque échantillon se décode comme une archive
//! (`adn decode <échantillon>.fasta`). Une lecture 2 qui s'est arrêtée dans l'insert n'en donne
//! que la fin : elle n'est pas écrite, et le bilan la compte.
//!
//! Les lectures simulées portent l'échantillon d'origine dans leur en-tête : `--truth` le
//! compare au rangement, et compte les fausses attributions.

use crate::output::{thousands, Printer};
use adn_core::fasta::{self, Record, Writer};
use adn_core::library::{place, Library, Placement};
use adn_simulation::truth_sample;
use anyhow::{bail, Context, Result};
use serde::Serialize;
use std::collections::BTreeMap;
use std::fs::File;
use std::io::BufReader;
use std::path::{Path, PathBuf};
use std::str::FromStr;

/// Un échantillon connu par ses index : `<i7>[+<i5>]`, ou `<i7>[+<i5>]=<nom>`. Chaque index est
/// un nom Nextera ou une séquence.
#[derive(Clone, Debug)]
pub struct DemuxSampleArg {
    i7: String,
    i5: Option<String>,
    name: String,
}

impl FromStr for DemuxSampleArg {
    type Err = String;

    fn from_str(text: &str) -> std::result::Result<Self, String> {
        const EXPECTED: &str = "attendu : <i7>[+<i5>], ou <i7>[+<i5>]=<nom>";
        let parts: Vec<&str> = text.split('=').collect();
        let (indexes, name) = match parts.as_slice() {
            [indexes] => (*indexes, *indexes),
            [indexes, name] => (*indexes, *name),
            _ => return Err(format!("{text} : {EXPECTED}")),
        };
        let (i7, i5) = match indexes.split_once('+') {
            Some((i7, i5)) => (i7, Some(i5)),
            None => (indexes, None),
        };
        if i7.is_empty() || name.is_empty() || i5 == Some("") {
            return Err(format!("{text} : {EXPECTED}"));
        };
        Ok(Self {
            i7: i7.to_string(),
            i5: i5.map(str::to_string),
            name: name.to_string(),
        })
    }
}

/// Une paire de lectures, telles que lues, prête à être rangée.
#[derive(Clone, Copy, Debug)]
pub struct RawPair<'a> {
    /// Identifiant commun aux lectures de la paire.
    pub id: &'a str,
    pub r1: &'a [u8],
    pub r2: &'a [u8],
    pub i7: &'a [u8],
    pub i5: Option<&'a [u8]>,
    /// L'échantillon d'origine, quand il est connu.
    pub origin: Option<&'a str>,
}

/// Le rangement des paires d'un échantillon.
#[derive(Clone, Debug, Default, Serialize)]
pub struct SampleCounts {
    pub nom: String,
    pub fichier: Option<String>,
    /// Paires rangées dans l'échantillon.
    pub paires: usize,
    /// Lectures écrites : les deux d'une paire quand elles contiennent l'insert depuis son début.
    pub lectures: usize,
    /// Erreurs comptées dans les index des paires rangées.
    pub erreurs_index: usize,
}

/// Le bilan d'un démultiplexage.
#[derive(Debug, Default, Serialize)]
pub struct Demultiplexed {
    pub paires: usize,
    /// En parallèle des échantillons de la bibliothèque.
    pub echantillons: Vec<SampleCounts>,
    pub ambigues: usize,
    pub inconnues: usize,
    /// Lectures 1 et 2 coupées d'un adaptateur.
    pub coupees_r1: usize,
    pub coupees_r2: usize,
    /// Lectures 2 arrêtées dans l'insert : sans son début, elles ne sont pas écrites.
    pub r2_partielles: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub verite: Option<Truth>,
}

/// Le rangement confronté à l'origine des lectures.
#[derive(Clone, Debug, Default, Serialize)]
pub struct Truth {
    pub justes: usize,
    /// Lectures rangées dans un autre échantillon que le leur.
    pub fausses: usize,
    /// Confusions, de l'échantillon d'origine vers celui où la lecture a été rangée.
    pub confusions: Vec<Confusion>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Confusion {
    pub origine: String,
    pub range: String,
    pub lectures: usize,
}

/// Ce qu'une lecture rangée devient : rang de son échantillon, en-tête (`<id>/1` ou `<id>/2`)
/// et séquence, dans le sens de l'insert.
type ReadSink<'a> = dyn FnMut(usize, &str, &[u8]) -> Result<()> + 'a;

/// Range les paires et coupe les adaptateurs. Chaque lecture qui contient l'insert depuis son
/// début passe à `sink`.
///
/// Avec `truth_sample` donné pour une paire, le rangement est confronté à l'origine.
pub fn demultiplex(
    library: &Library,
    pairs: &[RawPair<'_>],
    sink: &mut ReadSink<'_>,
) -> Result<Demultiplexed> {
    let mut report = Demultiplexed {
        paires: pairs.len(),
        echantillons: library
            .samples()
            .iter()
            .map(|sample| SampleCounts {
                nom: sample.name.clone(),
                ..SampleCounts::default()
            })
            .collect(),
        ..Demultiplexed::default()
    };
    let with_truth = pairs.iter().any(|pair| pair.origin.is_some());
    if with_truth {
        report.verite = Some(Truth::default());
    }
    let mut confusions: BTreeMap<(String, String), usize> = BTreeMap::new();
    for pair in pairs {
        match place(library, pair.r1, pair.r2, pair.i7, pair.i5) {
            Placement::Sample(reads) => {
                let counts = &mut report.echantillons[reads.sample];
                counts.paires += 1;
                counts.erreurs_index += reads.index_mismatches;
                if reads.r1.len() < pair.r1.len() {
                    report.coupees_r1 += 1;
                }
                if reads.r2_partial {
                    report.r2_partielles += 1;
                } else if pair.r2.len().saturating_sub(19) > reads.r2.len() {
                    report.coupees_r2 += 1;
                }
                if !reads.r1.is_empty() {
                    counts.lectures += 1;
                    sink(reads.sample, &format!("{}/1", pair.id), &reads.r1)?;
                }
                if !reads.r2.is_empty() {
                    counts.lectures += 1;
                    sink(reads.sample, &format!("{}/2", pair.id), &reads.r2)?;
                }
                if let Some(origin) = pair.origin {
                    let truth = report.verite.as_mut().unwrap();
                    let assigned = library.sample(reads.sample).name.clone();
                    if origin == assigned {
                        truth.justes += 1;
                    } else {
                        truth.fausses += 1;
                        *confusions
                            .entry((origin.to_string(), assigned))
                            .or_default() += 1;
                    }
                }
            }
            Placement::Ambiguous => report.ambigues += 1,
            Placement::Unknown => report.inconnues += 1,
        }
    }
    if let Some(truth) = &mut report.verite {
        truth.confusions = confusions
            .into_iter()
            .map(|((origine, range), lectures)| Confusion {
                origine,
                range,
                lectures,
            })
            .collect();
    }
    Ok(report)
}

/// L'identifiant d'une lecture : le premier mot de son en-tête.
fn read_id(header: &str) -> &str {
    header.split_whitespace().next().unwrap_or("")
}

/// La bibliothèque des échantillons déclarés à la commande.
fn declared(samples: &[DemuxSampleArg]) -> Result<Library> {
    let mut built = Vec::with_capacity(samples.len());
    for sample in samples {
        if sample.name.len() > 120
            || matches!(sample.name.as_str(), "." | "..")
            || sample
                .name
                .chars()
                .any(|c| "/\\:*?\"<>|".contains(c) || c.is_control())
        {
            bail!(
                "« {} » ne convient pas comme nom de fichier ; choisir un autre nom : \
                 --sample <i7>+<i5>=<nom>",
                sample.name
            );
        }
        built.push(adn_core::Sample {
            name: sample.name.clone(),
            i7: crate::commands::index(&sample.i7)?,
            i5: sample
                .i5
                .as_deref()
                .map(crate::commands::index)
                .transpose()?,
        });
    }
    Ok(Library::new(built)?)
}

/// Ce que la commande a reçu.
pub(crate) struct DemuxArgs<'a> {
    pub r1_path: &'a Path,
    pub r2_path: &'a Path,
    pub i7_path: &'a Path,
    pub i5_path: Option<&'a Path>,
    pub library_path: Option<&'a Path>,
    pub samples: &'a [DemuxSampleArg],
    pub output: &'a Path,
    pub truth: bool,
}

pub(crate) fn run(args: &DemuxArgs<'_>, out: &Printer) -> Result<()> {
    let DemuxArgs {
        r1_path,
        r2_path,
        i7_path,
        i5_path,
        library_path,
        samples,
        output,
        truth,
    } = *args;
    let library = match (library_path, samples.is_empty()) {
        (Some(_), false) => bail!("donner --library ou des --sample, pas les deux"),
        (Some(path), true) => {
            let records = crate::commands::read_reads(&[path.to_path_buf()])?;
            adn_core::library::read_pool(&records)
                .with_context(|| format!("{} n'est pas une bibliothèque", path.display()))?
                .0
        }
        (None, true) => {
            bail!(
                "aucun échantillon connu : donner --library <pool.fasta>, ou --sample \
                 <i7>[+<i5>][=<nom>]"
            )
        }
        (None, false) => declared(samples)?,
    };
    // Les paires se rangent l'une après l'autre, et les sorties s'écrivent au fil de l'eau : les
    // fichiers de lectures se lisent par blocs, sans jamais tenir entiers en mémoire — plusieurs
    // gigaoctets pour un run de séquençage.
    let mut sources = Sources::open(r1_path, r2_path, i7_path, i5_path)?;
    let mut block = Block::default();

    let mut writers: Vec<Option<Writer>> = library.samples().iter().map(|_| None).collect();
    let paths: Vec<String> = library
        .samples()
        .iter()
        .map(|sample| {
            output
                .join(format!("{}.fasta", sample.name))
                .display()
                .to_string()
        })
        .collect();
    let mut report = Demultiplexed {
        echantillons: library
            .samples()
            .iter()
            .map(|sample| SampleCounts {
                nom: sample.name.clone(),
                ..SampleCounts::default()
            })
            .collect(),
        ..Demultiplexed::default()
    };
    // Une lecture illisible ou des lectures mal appariées arrêtent tout : les fichiers en cours
    // d'écriture sont abandonnés, temporaires compris, et aucune sortie ne reste à moitié faite.
    let mut prepared = false;
    loop {
        let pairs = sources.block(&mut block, truth)?;
        if pairs.is_empty() {
            break;
        }
        // Le dossier des sorties n'apparaît qu'avec la première lecture à ranger.
        if !prepared {
            std::fs::create_dir_all(output)
                .with_context(|| format!("impossible de créer {}", output.display()))?;
            prepared = true;
        }
        let ranged = demultiplex(&library, &pairs, &mut |sample, id, sequence| {
            let path = &paths[sample];
            if writers[sample].is_none() {
                writers[sample] = Some(Writer::create(path).with_context(|| {
                    format!("impossible d'écrire {}", Path::new(path).display())
                })?);
            }
            writers[sample]
                .as_mut()
                .unwrap()
                .write(id, sequence)
                .map_err(anyhow::Error::from)
        })?;
        report.absorb(ranged);
    }
    for (rank, writer) in writers.into_iter().enumerate() {
        if let Some(writer) = writer {
            writer.finish()?;
            report.echantillons[rank].fichier = Some(paths[rank].clone());
        }
    }

    out.finish(&report, || {
        let mut text = format!(
            "Démultiplexage de {} : {} échantillons, sortie dans {}\n\n",
            accord(report.paires, "paire de lectures", "paires de lectures"),
            library.samples().len(),
            output.display()
        );
        text.push_str(&format!(
            "{:<24} {:>10} {:>12}  {}\n",
            "Échantillon", "Paires", "Lectures", "Fichier"
        ));
        for sample in &report.echantillons {
            text.push_str(&format!(
                "{:<24} {:>10} {:>12}  {}\n",
                sample.nom,
                thousands(sample.paires as u64),
                thousands(sample.lectures as u64),
                sample.fichier.as_deref().unwrap_or("aucune lecture")
            ));
        }
        text.push_str(&format!(
            "{:<24} {:>10}\n",
            "Sans réponse (ambiguës)",
            thousands(report.ambigues as u64)
        ));
        text.push_str(&format!(
            "{:<24} {:>10}\n",
            "Sans réponse (inconnues)",
            thousands(report.inconnues as u64)
        ));
        text.push_str(&format!(
            "{:<24} {:>10}  lectures 1 ; {} lectures 2\n",
            "Découpées d'un adaptateur",
            thousands(report.coupees_r1 as u64),
            thousands(report.coupees_r2 as u64)
        ));
        text.push_str(&format!(
            "{:<24} {:>10}  arrêtées dans l'insert : sans son début, non écrites\n",
            "Lectures 2 partielles",
            thousands(report.r2_partielles as u64)
        ));
        if let Some(truth) = &report.verite {
            text.push_str(&format!(
                "{:<24} {:>10}  justes ; {} fausses\n",
                "Origine des lectures",
                thousands(truth.justes as u64),
                thousands(truth.fausses as u64)
            ));
            for confusion in &truth.confusions {
                text.push_str(&format!(
                    "    {} → {} : {} lectures\n",
                    confusion.origine,
                    confusion.range,
                    thousands(confusion.lectures as u64)
                ));
            }
        }
        text.push_str("Chaque échantillon se décode : adn decode <fichier>\n");
        text
    })
}

impl Demultiplexed {
    /// Ajoute le bilan d'un bloc de paires au bilan de la commande.
    fn absorb(&mut self, part: Demultiplexed) {
        self.paires += part.paires;
        self.ambigues += part.ambigues;
        self.inconnues += part.inconnues;
        self.coupees_r1 += part.coupees_r1;
        self.coupees_r2 += part.coupees_r2;
        self.r2_partielles += part.r2_partielles;
        for (whole, part) in self.echantillons.iter_mut().zip(part.echantillons) {
            whole.paires += part.paires;
            whole.lectures += part.lectures;
            whole.erreurs_index += part.erreurs_index;
        }
        if let Some(part) = part.verite {
            let whole = self.verite.get_or_insert_with(Truth::default);
            whole.justes += part.justes;
            whole.fausses += part.fausses;
            for confusion in part.confusions {
                match whole
                    .confusions
                    .iter_mut()
                    .find(|seen| seen.origine == confusion.origine && seen.range == confusion.range)
                {
                    Some(seen) => seen.lectures += confusion.lectures,
                    None => whole.confusions.push(confusion),
                }
            }
            whole
                .confusions
                .sort_by(|a, b| (&a.origine, &a.range).cmp(&(&b.origine, &b.range)));
        }
    }
}

/// Paires d'un bloc. La mémoire d'un démultiplexage ne dépend pas de la taille des fichiers :
/// huit mille paires de lectures tiennent en quelques méga-octets.
const BLOCK: usize = 8192;

/// Les noms des fichiers, dans l'ordre où ils sont lus.
const LABELS: [&str; 4] = ["R1", "R2", "i7", "i5"];

/// Un fichier de lectures, ouvert.
type Reads = fasta::Reader<BufReader<File>>;

/// Les fichiers de lectures, lus rangée par rangée.
struct Sources {
    files: [Option<Reads>; 3],
    i5: Option<Reads>,
    paths: Vec<PathBuf>,
    /// Lectures lues de chaque fichier.
    counts: [usize; 4],
}

impl Sources {
    fn open(r1: &Path, r2: &Path, i7: &Path, i5: Option<&Path>) -> Result<Self> {
        let open = |path: &Path| {
            fasta::Reader::open(path)
                .with_context(|| format!("impossible de lire {}", path.display()))
        };
        let mut paths = vec![r1.to_path_buf(), r2.to_path_buf(), i7.to_path_buf()];
        if let Some(path) = i5 {
            paths.push(path.to_path_buf());
        }
        Ok(Self {
            files: [Some(open(r1)?), Some(open(r2)?), Some(open(i7)?)],
            i5: i5.map(open).transpose()?,
            paths,
            counts: [0; 4],
        })
    }

    /// Le nombre de fichiers, l'index i5 étant facultatif.
    fn len(&self) -> usize {
        3 + usize::from(self.i5.is_some())
    }

    /// Le fichier de rang `rank`.
    fn reader(&mut self, rank: usize) -> &mut Reads {
        match rank {
            0..=2 => self.files[rank].as_mut().expect("ouvert"),
            3 => self.i5.as_mut().expect("présent"),
            _ => unreachable!("quatre fichiers au plus"),
        }
    }

    /// La rangée de lectures suivante ; `None` à la fin de tous les fichiers. Des fichiers qui
    /// n'ont pas le même nombre de lectures s'arrêtent ici — un fichier vide en premier lieu,
    /// et avec le décompte exact.
    fn next(&mut self) -> Result<Option<[Option<Record>; 4]>> {
        let files = self.len();
        let mut row: [Option<Record>; 4] = std::array::from_fn(|_| None);
        for (rank, record) in row.iter_mut().enumerate().take(files) {
            *record = self.reader(rank).next().transpose()?;
        }
        let found = row[..files]
            .iter()
            .filter(|record| record.is_some())
            .count();
        if found == 0 {
            return Ok(None);
        }
        if found != files {
            for (rank, record) in row.iter().enumerate().take(files) {
                if record.is_some() {
                    self.counts[rank] += 1 + rest(self.reader(rank))?;
                }
            }
            if let Some(empty) = (0..files).find(|&rank| self.counts[rank] == 0) {
                bail!(
                    "{} ne contient aucune séquence",
                    self.paths[empty].display()
                );
            }
            let i5 = if files == 4 {
                format!(", i5 {}", self.counts[3])
            } else {
                String::new()
            };
            bail!(
                "les fichiers de lectures n'ont pas le même nombre de lectures : R1 {}, R2 {}, i7 {}{i5}",
                self.counts[0],
                self.counts[1],
                self.counts[2]
            );
        }
        for count in &mut self.counts[..files] {
            *count += 1;
        }
        Ok(Some(row))
    }

    /// Lit le bloc suivant dans `block`, vérifie l'appariement de ses rangées, et rend ses
    /// paires. Vide à la fin des fichiers.
    fn block<'a>(&mut self, block: &'a mut Block, truth: bool) -> Result<Vec<RawPair<'a>>> {
        block.clear();
        while block.records[0].len() < BLOCK {
            let Some(row) = self.next()? else {
                break;
            };
            for (records, record) in block.records.iter_mut().zip(row) {
                let Some(record) = record else {
                    continue;
                };
                // Les lectures de la version 0.1 ne sont plus lues.
                if record.header.contains(fasta::LEGACY_MARKER) {
                    bail!("{}", fasta::LEGACY_HINT);
                }
                records.push(record);
            }
        }
        // Le rang d'une lecture compte depuis le début des fichiers.
        let before = self.counts[0] - block.records[0].len();
        let files = self.len();
        let mut pairs = Vec::with_capacity(block.records[0].len());
        for rank in 0..block.records[0].len() {
            let id = read_id(&block.records[0][rank].header);
            for (label, records) in LABELS[1..files].iter().zip(&block.records[1..files]) {
                let other = read_id(&records[rank].header);
                if other != id {
                    bail!(
                        "les lectures {label} et R1 ne sont pas appariées au rang {} : {other} face à {id}",
                        before + rank + 1
                    );
                }
            }
            let origin = truth
                .then(|| truth_sample(&block.records[0][rank].header))
                .flatten();
            if truth && origin.is_none() {
                bail!(
                    "la lecture {id} ne porte pas l'échantillon d'origine dans son en-tête ; \
                     --truth s'applique aux lectures d'`adn simulate --library`"
                );
            }
            pairs.push(RawPair {
                id,
                r1: &block.records[0][rank].sequence,
                r2: &block.records[1][rank].sequence,
                i7: &block.records[2][rank].sequence,
                i5: (files == 4).then(|| block.records[3][rank].sequence.as_slice()),
                origin,
            });
        }
        Ok(pairs)
    }
}

/// Combien de lectures reste-t-il dans un fichier, lu jusqu'au bout.
fn rest(reader: &mut Reads) -> Result<usize> {
    let mut left = 0usize;
    while reader.next().transpose()?.is_some() {
        left += 1;
    }
    Ok(left)
}

/// Les lectures d'un bloc, avant d'être rangées.
#[derive(Default)]
struct Block {
    records: [Vec<Record>; 4],
}

impl Block {
    fn clear(&mut self) {
        for records in &mut self.records {
            records.clear();
        }
    }
}

/// Accorde un nom avec son nombre : « 1 paire de lectures », « 12 paires de lectures ».
fn accord(count: usize, singular: &str, plural: &str) -> String {
    if count == 1 {
        format!("{} {singular}", thousands(count as u64))
    } else {
        format!("{} {plural}", thousands(count as u64))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sample_arguments_are_parsed() {
        let both: DemuxSampleArg = "N701+N501".parse().unwrap();
        assert_eq!(both.i7, "N701");
        assert_eq!(both.i5.as_deref(), Some("N501"));
        assert_eq!(both.name, "N701+N501");
        let named: DemuxSampleArg = "TAAGGCGA+TAGATCGC=photo".parse().unwrap();
        assert_eq!(named.name, "photo");
        assert_eq!(named.i7, "TAAGGCGA");
        let single: DemuxSampleArg = "N703=soleil".parse().unwrap();
        assert_eq!(single.i5, None);
        for bad in ["", "=nom", "N701=", "a=b=c", "+N501"] {
            assert!(bad.parse::<DemuxSampleArg>().is_err(), "{bad}");
        }
        assert!(declared(&["N701=../ailleurs".parse().unwrap()]).is_err());
        assert!(declared(&["N701+N501".parse().unwrap()]).is_ok());
        assert_eq!(accord(1, "paire", "paires"), "1 paire");
        assert_eq!(accord(1000, "paire", "paires"), "1\u{202F}000 paires");
    }

    #[test]
    fn index_errors_are_counted_per_sample() {
        // Régression : le compte était sérialisé dans le rapport, et restait à zéro.
        let library = adn_core::Library::new(vec![
            adn_core::Sample {
                name: "a".into(),
                i7: crate::commands::index("TAAGGCGA").unwrap(),
                i5: None,
            },
            adn_core::Sample {
                name: "b".into(),
                i7: crate::commands::index("CGTACTAG").unwrap(),
                i5: None,
            },
        ])
        .unwrap();
        let pair = |id: &'static str, i7: &'static [u8]| RawPair {
            id,
            r1: b"ACGT",
            r2: b"ACGT",
            i7,
            i5: None,
            origin: None,
        };
        let pairs = [
            pair("exact", b"CGTACTAG"),
            pair("une erreur", b"TAAGGCGT"),
            pair("l'autre sens", b"TCGCCTTA"),
            pair("inconnue", b"ACGTACGT"),
        ];
        let report = demultiplex(&library, &pairs, &mut |_, _, _| Ok(())).unwrap();
        assert_eq!(report.echantillons[0].erreurs_index, 1);
        assert_eq!(report.echantillons[0].paires, 2);
        assert_eq!(report.echantillons[1].erreurs_index, 0);
        assert_eq!(report.echantillons[1].paires, 1);
        assert_eq!(report.inconnues, 1);
    }

    /// Un fichier de `count` lectures FASTQ, dont l'en-tête de rang `rank` est donné par `id`.
    fn fastq(path: &Path, count: usize, id: impl Fn(usize) -> String) {
        let mut text = String::new();
        for rank in 0..count {
            text.push_str(&format!("@{}\nACGT\n+\nIIII\n", id(rank)));
        }
        std::fs::write(path, text).unwrap();
    }

    #[test]
    fn reads_cross_block_boundaries_and_mispairings_keep_their_rank() {
        // Les fichiers se lisent par blocs : une paire mal appariée après la première frontière
        // doit être reconnue, et rangée au bon rang.
        let directory =
            std::env::temp_dir().join(format!("adn-demux-blocks-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&directory);
        std::fs::create_dir_all(&directory).unwrap();
        let (r1, r2, i7) = (
            directory.join("r1.fastq"),
            directory.join("r2.fastq"),
            directory.join("i7.fastq"),
        );
        let aligned = |rank: usize| format!("read{rank}");
        let count = 2 * BLOCK + 5;
        // Lit les trois fichiers bloc par bloc, en contrôlant chaque paire ; rend la taille des
        // blocs.
        let read_all = || -> Result<Vec<usize>> {
            let mut sources = Sources::open(&r1, &r2, &i7, None)?;
            let mut block = Block::default();
            let mut sizes = Vec::new();
            loop {
                let before: usize = sizes.iter().sum();
                let pairs = sources.block(&mut block, false)?;
                if pairs.is_empty() {
                    return Ok(sizes);
                }
                for (offset, pair) in pairs.iter().enumerate() {
                    assert_eq!(pair.id, aligned(before + offset));
                }
                sizes.push(pairs.len());
            }
        };

        // Appariées : deux blocs pleins, un dernier partiel, puis rien.
        fastq(&r1, count, aligned);
        fastq(&r2, count, aligned);
        fastq(&i7, count, aligned);
        assert_eq!(read_all().unwrap(), [BLOCK, BLOCK, 5]);

        // Une lecture R2 d'un autre nom juste après la première frontière.
        fastq(&r2, count, |rank| {
            if rank == BLOCK + 3 {
                "ailleurs".to_string()
            } else {
                aligned(rank)
            }
        });
        let error = read_all().unwrap_err().to_string();
        assert!(
            error.contains("les lectures R2 et R1 ne sont pas appariées"),
            "{error}"
        );
        assert!(error.contains(&format!("au rang {}", BLOCK + 4)), "{error}");

        // Un fichier plus court : le décompte est exact, lu jusqu'au bout.
        fastq(&r2, count - 7, aligned);
        let error = read_all().unwrap_err().to_string();
        assert!(
            error.contains(&format!("R1 {count}, R2 {}, i7 {count}", count - 7)),
            "{error}"
        );
        fastq(&r2, 1, aligned);
        let error = read_all().unwrap_err().to_string();
        assert!(
            error.contains(&format!("R1 {count}, R2 1, i7 {count}")),
            "{error}"
        );

        // Un fichier vide.
        fastq(&r2, 0, aligned);
        let error = read_all().unwrap_err().to_string();
        assert!(
            error.contains("r2.fastq ne contient aucune séquence"),
            "{error}"
        );
        let _ = std::fs::remove_dir_all(&directory);
    }
}
