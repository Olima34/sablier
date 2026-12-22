//! Connecteur lecture seule.
//!
//! Petit serveur HTTP local qui expose une vue filtrée des données de
//! Sablier, pour être interrogé par l'assistant de Vivi via Tailscale
//! Serve (HTTPS privé sur le MagicDNS du Mac). Principes :
//!
//! - Écoute sur 127.0.0.1 uniquement ; rien n'est exposé sur le réseau
//!   local ni sur Internet. Seul `tailscale serve` fait le pont.
//! - Lecture seule stricte : seules les requêtes GET existent, aucun
//!   handler n'écrit, ni dans les fichiers ni dans l'état.
//! - Clé API obligatoire en en-tête `X-API-Key`, comparée en temps
//!   constant à son empreinte SHA-256 stockée dans connecteur.json
//!   (hors du dossier Donnees : ni exporté, ni sauvegardé avec elles).
//! - Listes blanches de champs : `reglages.json` n'est jamais servi
//!   (IBAN, SIRET, identité du client), et les factures sont servies
//!   sans leurs blocs `prestataire` et `client` figés, qui contiennent
//!   les mêmes informations.
//! - Les données sont lues par `Donnees::instantane`, qui ne renomme
//!   rien et ne purge rien (contrairement à `lire_tout`) : le serveur
//!   ne doit avoir aucun effet de bord sur l'application.

use std::fs;
use std::io::Read;
use std::path::Path;
use std::thread;

use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::donnees::Donnees;

/// Port par défaut si connecteur.json n'en précise pas.
pub const PORT_DEFAUT: u16 = 47821;

pub struct ConfigConnecteur {
    pub port: u16,
    /// Empreinte SHA-256 hexadécimale de la clé API.
    pub cle_sha256: String,
}

/// Lit la configuration du connecteur. Absente, illisible ou
/// `"actif": false` : le serveur ne démarre pas (opt-in explicite).
///
/// Format attendu, dans ~/Library/Application Support/Sablier/ :
///   { "actif": true, "port": 47821, "cleSha256": "<64 hex>" }
pub fn charger_config(chemin: &Path) -> Option<ConfigConnecteur> {
    let texte = fs::read_to_string(chemin).ok()?;
    let v: Value = serde_json::from_str(&texte).ok()?;
    if v.get("actif").and_then(Value::as_bool) != Some(true) {
        return None;
    }
    let cle = v.get("cleSha256")?.as_str()?.to_ascii_lowercase();
    if cle.len() != 64 || !cle.bytes().all(|b| b.is_ascii_hexdigit()) {
        eprintln!("[connecteur] cleSha256 invalide, serveur non démarré");
        return None;
    }
    let port = v
        .get("port")
        .and_then(Value::as_u64)
        .and_then(|p| u16::try_from(p).ok())
        .filter(|p| *p >= 1024)
        .unwrap_or(PORT_DEFAUT);
    Some(ConfigConnecteur { port, cle_sha256: cle })
}

/// Génère une clé API (32 octets d'aléa système, en hexadécimal).
/// À appeler depuis les Réglages le jour où l'activation y sera
/// proposée : la clé n'est affichée qu'une fois, seule son empreinte
/// est conservée. En attendant, la clé se génère à la main (voir
/// docs/connecteur.md).
#[allow(dead_code)]
pub fn generer_cle() -> std::io::Result<String> {
    let mut octets = [0u8; 32];
    let mut f = fs::File::open("/dev/urandom")?;
    f.read_exact(&mut octets)?;
    Ok(hex(&octets))
}

pub fn empreinte(cle: &str) -> String {
    hex(&Sha256::digest(cle.as_bytes()))
}

fn hex(octets: &[u8]) -> String {
    octets.iter().map(|b| format!("{b:02x}")).collect()
}

/// Comparaison en temps constant (les longueurs égales sont requises).
fn egal_temps_constant(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for i in 0..a.len() {
        diff |= a[i] ^ b[i];
    }
    diff == 0
}

fn cle_valide(entete: Option<&str>, attendue_sha256: &str) -> bool {
    match entete {
        Some(cle) if !cle.is_empty() => egal_temps_constant(&empreinte(cle), attendue_sha256),
        _ => false,
    }
}

/* ---------------- Démarrage ---------------- */

/// Démarre le serveur dans un fil dédié. Un échec (port occupé, par
/// exemple une autre instance) est journalisé et n'empêche jamais
/// l'application de démarrer.
pub fn demarrer(donnees: &'static Donnees, config: ConfigConnecteur, version: String) {
    thread::spawn(move || {
        let adresse = format!("127.0.0.1:{}", config.port);
        let serveur = match tiny_http::Server::http(&adresse) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("[connecteur] écoute {adresse} impossible : {e}");
                return;
            }
        };
        eprintln!("[connecteur] lecture seule sur http://{adresse}");
        for requete in serveur.incoming_requests() {
            // Un fil par requête : un client lent ne bloque pas les
            // autres. Le trafic attendu est de quelques requêtes par
            // jour, aucun pool n'est nécessaire.
            let version = version.clone();
            let cle = config.cle_sha256.clone();
            thread::spawn(move || repondre(requete, donnees, &cle, &version));
        }
    });
}

fn repondre(mut requete: tiny_http::Request, donnees: &Donnees, cle_sha256: &str, version: &str) {
    let methode = requete.method().as_str().to_string();
    let url = requete.url().to_string();
    let entete_cle = requete
        .headers()
        .iter()
        .find(|h| h.field.equiv("X-API-Key"))
        .map(|h| h.value.as_str().to_string());
    // Corps ignoré (GET sans corps) mais drainé pour fermer proprement.
    let mut corps = Vec::new();
    let _ = requete.as_reader().take(64 * 1024).read_to_end(&mut corps);

    let (statut, valeur) = traiter(&methode, &url, entete_cle.as_deref(), cle_sha256, version, &|nom| {
        donnees.instantane(nom)
    });

    // Journal d'audit minimal : jamais la clé, jamais les données.
    eprintln!("[connecteur] {methode} {} -> {statut}", url.split('?').next().unwrap_or(""));

    let texte = serde_json::to_string(&valeur).unwrap_or_else(|_| "{}".into());
    let reponse = tiny_http::Response::from_string(texte)
        .with_status_code(statut)
        .with_header(tiny_http::Header::from_bytes(&b"Content-Type"[..], &b"application/json; charset=utf-8"[..]).unwrap())
        .with_header(tiny_http::Header::from_bytes(&b"Cache-Control"[..], &b"no-store"[..]).unwrap());
    let _ = requete.respond(reponse);
}

/* ---------------- Routage (fonctions pures, testables) ---------------- */

/// Point d'entrée du routage. `lire` fournit l'instantané d'un fichier
/// de données par son nom ("factures", "journal", ...), ou None.
/// Renvoie (statut HTTP, corps JSON).
pub fn traiter(
    methode: &str,
    url: &str,
    cle_entete: Option<&str>,
    cle_sha256: &str,
    version: &str,
    lire: &dyn Fn(&str) -> Option<Value>,
) -> (u16, Value) {
    if methode != "GET" {
        return (405, json!({ "erreur": "lecture seule : GET uniquement" }));
    }
    if !cle_valide(cle_entete, cle_sha256) {
        return (401, json!({ "erreur": "clé API absente ou invalide" }));
    }
    let (chemin, params) = decouper_url(url);
    let segments: Vec<&str> = chemin.split('/').filter(|s| !s.is_empty()).collect();
    match segments.as_slice() {
        ["v1", "sante"] => (200, json!({ "ok": true, "app": "Sablier", "version": version, "lectureSeule": true })),
        ["v1", "resume"] => (200, resume(lire)),
        ["v1", "factures"] => (200, factures(lire, &params)),
        ["v1", "factures", numero] => match facture(lire, numero) {
            Some(f) => (200, f),
            None => (404, json!({ "erreur": "facture introuvable" })),
        },
        ["v1", "journal"] => match journal(lire, &params) {
            Ok(v) => (200, v),
            Err(e) => (400, json!({ "erreur": e })),
        },
        ["v1", "taches"] => (200, taches(lire, &params)),
        ["v1", "echeances"] => (200, echeances(lire, &params)),
        _ => (404, json!({ "erreur": "route inconnue" })),
    }
}

fn decouper_url(url: &str) -> (String, Map<String, Value>) {
    let (chemin, requete) = url.split_once('?').unwrap_or((url, ""));
    let mut params = Map::new();
    for paire in requete.split('&').filter(|p| !p.is_empty()) {
        let (k, v) = paire.split_once('=').unwrap_or((paire, ""));
        params.insert(decoder(k), Value::String(decoder(v)));
    }
    (chemin.to_string(), params)
}

/// Décodage pourcent minimal (les paramètres attendus sont simples :
/// mois, statut, année, jours).
fn decoder(s: &str) -> String {
    let octets = s.replace('+', " ").into_bytes();
    let mut out = Vec::with_capacity(octets.len());
    let mut i = 0;
    while i < octets.len() {
        if octets[i] == b'%' && i + 2 < octets.len() {
            if let Ok(n) = u8::from_str_radix(std::str::from_utf8(&octets[i + 1..i + 3]).unwrap_or(""), 16) {
                out.push(n);
                i += 3;
                continue;
            }
        }
        out.push(octets[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn param<'a>(params: &'a Map<String, Value>, nom: &str) -> Option<&'a str> {
    params.get(nom).and_then(Value::as_str).filter(|s| !s.is_empty())
}

fn tableau<'a>(racine: &'a Option<Value>, cle: &str) -> Vec<&'a Value> {
    racine
        .as_ref()
        .and_then(|v| v.get(cle))
        .and_then(Value::as_array)
        .map(|a| a.iter().filter(|x| x.is_object()).collect())
        .unwrap_or_default()
}

fn texte<'a>(o: &'a Value, cle: &str) -> &'a str {
    o.get(cle).and_then(Value::as_str).unwrap_or("")
}

fn nombre(o: &Value, cle: &str) -> f64 {
    o.get(cle).and_then(Value::as_f64).unwrap_or(0.0)
}

fn arrondir2(x: f64) -> f64 {
    (x * 100.0).round() / 100.0
}

fn aujourdhui() -> String {
    chrono::Local::now().format("%Y-%m-%d").to_string()
}

/* ---------------- Vues filtrées (listes blanches) ---------------- */

/// Champs d'une facture servis par le connecteur. Volontairement
/// absents : `prestataire` et `client` (identités, IBAN, BIC figés
/// dans la facture), `entreesIds` et le détail des lignes sauf
/// demande explicite via /v1/factures/<numero>.
const CHAMPS_FACTURE: [&str; 13] = [
    "id", "numero", "mois", "dateEmission", "dateEcheance", "delaiPaiement",
    "minutesPassees", "minutesFacturees", "heuresFacturees", "montantHT",
    "frais", "total", "statut",
];

fn vue_facture(f: &Value, avec_lignes: bool) -> Value {
    let mut out = Map::new();
    for cle in CHAMPS_FACTURE {
        if let Some(v) = f.get(cle) {
            out.insert(cle.into(), v.clone());
        }
    }
    out.insert("datePaiement".into(), f.get("datePaiement").cloned().unwrap_or(Value::Null));
    out.insert("modePaiement".into(), f.get("modePaiement").cloned().unwrap_or(json!("")));
    if avec_lignes {
        let lignes: Vec<Value> = tableau(&Some(f.clone()), "lignes")
            .iter()
            .map(|l| {
                json!({
                    "date": texte(l, "date"),
                    "axe": texte(l, "axe"),
                    "intervention": texte(l, "intervention"),
                    "moisFacturation": l.get("moisFacturation").cloned().unwrap_or(Value::Null),
                    "minutes": nombre(l, "minutes"),
                    "minutesFacturables": nombre(l, "minutesFacturables"),
                    "montant": nombre(l, "montant"),
                    "facturable": l.get("facturable").and_then(Value::as_bool).unwrap_or(true),
                    "forfait": l.get("forfait").cloned().unwrap_or(Value::Null),
                })
            })
            .collect();
        out.insert("lignes".into(), Value::Array(lignes));
    }
    Value::Object(out)
}

fn factures(lire: &dyn Fn(&str) -> Option<Value>, params: &Map<String, Value>) -> Value {
    let racine = lire("factures");
    let statut = param(params, "statut");
    let annee = param(params, "annee");
    let mut liste: Vec<Value> = tableau(&racine, "factures")
        .into_iter()
        .filter(|f| statut.is_none_or(|s| texte(f, "statut") == s))
        .filter(|f| annee.is_none_or(|a| texte(f, "numero").starts_with(a)))
        .map(|f| vue_facture(f, false))
        .collect();
    liste.sort_by(|a, b| texte(b, "numero").cmp(texte(a, "numero")));
    json!({ "factures": liste })
}

fn facture(lire: &dyn Fn(&str) -> Option<Value>, numero: &str) -> Option<Value> {
    let racine = lire("factures");
    tableau(&racine, "factures")
        .into_iter()
        .find(|f| texte(f, "numero") == numero)
        .map(|f| vue_facture(f, true))
}

fn mois_valide(m: &str) -> bool {
    let b = m.as_bytes();
    b.len() == 7
        && b[4] == b'-'
        && b[..4].iter().all(|c| c.is_ascii_digit())
        && m[5..7].parse::<u32>().is_ok_and(|mois| (1..=12).contains(&mois))
}

/// Mois de facturation d'une ligne : même règle que js/calculs.js
/// (moisFacturationDe) : le champ s'il est valide, sinon le mois
/// de la date de travail.
fn mois_facturation(e: &Value) -> String {
    let m = texte(e, "moisFacturation");
    if mois_valide(m) {
        m.to_string()
    } else {
        texte(e, "date").chars().take(7).collect()
    }
}

fn journal(lire: &dyn Fn(&str) -> Option<Value>, params: &Map<String, Value>) -> Result<Value, String> {
    let mois = match param(params, "mois") {
        Some(m) if mois_valide(m) => m.to_string(),
        Some(_) => return Err("paramètre mois attendu au format AAAA-MM".into()),
        None => aujourdhui().chars().take(7).collect(),
    };
    let racine = lire("journal");
    let mut entrees: Vec<Value> = tableau(&racine, "entrees")
        .into_iter()
        .filter(|e| mois_facturation(e) == mois)
        .map(|e| {
            json!({
                "id": texte(e, "id"),
                "date": texte(e, "date"),
                "moisFacturation": mois_facturation(e),
                "axe": texte(e, "axe"),
                "intervention": texte(e, "intervention"),
                "detail": texte(e, "detail"),
                "debut": e.get("debut").cloned().unwrap_or(Value::Null),
                "fin": e.get("fin").cloned().unwrap_or(Value::Null),
                "minutes": nombre(e, "minutes"),
                "facturable": e.get("facturable").and_then(Value::as_bool).unwrap_or(true),
                "forfait": e.get("forfait").cloned().unwrap_or(Value::Null),
                "tache": e.get("tache").cloned().unwrap_or(Value::Null),
            })
        })
        .collect();
    entrees.sort_by(|a, b| texte(a, "date").cmp(texte(b, "date")));
    let minutes: f64 = entrees.iter().map(|e| nombre(e, "minutes")).sum();
    Ok(json!({ "mois": mois, "entrees": entrees, "totalMinutes": minutes }))
}

fn taches(lire: &dyn Fn(&str) -> Option<Value>, params: &Map<String, Value>) -> Value {
    let racine = lire("chantiers");
    // Par défaut : les tâches ouvertes. statut=toutes pour tout voir,
    // ou un statut précis (a-faire, en-cours, fait, idee).
    let statut = param(params, "statut").unwrap_or("ouvertes");
    let mut liste: Vec<Value> = tableau(&racine, "taches")
        .into_iter()
        .filter(|t| match statut {
            "toutes" => true,
            "ouvertes" => matches!(texte(t, "statut"), "a-faire" | "en-cours"),
            s => texte(t, "statut") == s,
        })
        .map(|t| {
            // Absents volontairement : pieces (noms de fichiers joints),
            // notes liées et journal d'avancement.
            json!({
                "id": texte(t, "id"),
                "titre": texte(t, "titre"),
                "description": texte(t, "description"),
                "statut": texte(t, "statut"),
                "axe": texte(t, "axe"),
                "priorite": texte(t, "priorite"),
                "echeance": t.get("echeance").cloned().unwrap_or(Value::Null),
                "creeLe": texte(t, "creeLe"),
                "modifieLe": texte(t, "modifieLe"),
                "faitLe": t.get("faitLe").cloned().unwrap_or(Value::Null),
                "etapes": tableau(&Some((*t).clone()), "etapes").len(),
            })
        })
        .collect();
    liste.sort_by(|a, b| {
        let (ea, eb) = (texte(a, "echeance"), texte(b, "echeance"));
        match (ea.is_empty(), eb.is_empty()) {
            (true, false) => std::cmp::Ordering::Greater,
            (false, true) => std::cmp::Ordering::Less,
            _ => ea.cmp(eb),
        }
    });
    json!({ "taches": liste })
}

fn echeances(lire: &dyn Fn(&str) -> Option<Value>, params: &Map<String, Value>) -> Value {
    let racine = lire("echeances");
    let jours: i64 = param(params, "jours").and_then(|j| j.parse().ok()).unwrap_or(90).clamp(0, 3660);
    let inclure_faites = param(params, "faites") == Some("1");
    let debut = aujourdhui();
    let fin = (chrono::Local::now().date_naive() + chrono::Duration::days(jours))
        .format("%Y-%m-%d")
        .to_string();
    let mut liste: Vec<Value> = tableau(&racine, "echeances")
        .into_iter()
        .filter(|e| inclure_faites || e.get("fait").and_then(Value::as_bool) != Some(true))
        .filter(|e| {
            let d = texte(e, "date");
            d >= debut.as_str() && d <= fin.as_str()
        })
        .map(|e| {
            json!({
                "id": texte(e, "id"),
                "date": texte(e, "date"),
                "titre": texte(e, "titre"),
                "detail": texte(e, "detail"),
                "type": texte(e, "type"),
                "fait": e.get("fait").and_then(Value::as_bool).unwrap_or(false),
            })
        })
        .collect();
    liste.sort_by(|a, b| texte(a, "date").cmp(texte(b, "date")));
    json!({ "echeances": liste, "horizonJours": jours })
}

/// Résumé calculé uniquement à partir de champs déjà stockés : le
/// moteur de facturation (arrondi, relevé, cotisations) reste dans
/// js/calculs.js et n'est pas dupliqué ici, pour éviter toute
/// divergence entre ce que dit le connecteur et ce qu'affiche l'app.
fn resume(lire: &dyn Fn(&str) -> Option<Value>) -> Value {
    let jour = aujourdhui();
    let mois = jour.chars().take(7).collect::<String>();
    let annee = jour.chars().take(4).collect::<String>();

    let racine_factures = lire("factures");
    let toutes = tableau(&racine_factures, "factures");
    let impayees: Vec<&&Value> = toutes.iter().filter(|f| texte(f, "statut") != "payee").collect();
    let en_retard: Vec<&&Value> = impayees
        .iter()
        .copied()
        .filter(|f| !texte(f, "dateEcheance").is_empty() && texte(f, "dateEcheance") < jour.as_str())
        .collect();
    let encaisse_annee: f64 = toutes
        .iter()
        .filter(|f| texte(f, "statut") == "payee" && texte(f, "datePaiement").starts_with(&annee))
        .map(|f| nombre(f, "total"))
        .sum();
    let emis_annee: f64 = toutes
        .iter()
        .filter(|f| texte(f, "numero").starts_with(&annee))
        .map(|f| nombre(f, "total"))
        .sum();

    let racine_journal = lire("journal");
    let entrees_mois: Vec<&Value> = tableau(&racine_journal, "entrees")
        .into_iter()
        .filter(|e| mois_facturation(e) == mois)
        .collect();
    let minutes_mois: f64 = entrees_mois.iter().map(|e| nombre(e, "minutes")).sum();

    let racine_taches = lire("chantiers");
    let ouvertes: Vec<&Value> = tableau(&racine_taches, "taches")
        .into_iter()
        .filter(|t| matches!(texte(t, "statut"), "a-faire" | "en-cours"))
        .collect();
    let taches_en_retard = ouvertes
        .iter()
        .filter(|t| !texte(t, "echeance").is_empty() && texte(t, "echeance") < jour.as_str())
        .count();

    let chrono_en_cours = lire("chrono")
        .and_then(|c| c.get("enCours").cloned())
        .filter(|c| c.is_object())
        .map(|c| {
            json!({
                "debut": texte(&c, "debut"),
                "axe": texte(&c, "axe"),
                "intervention": texte(&c, "intervention"),
            })
        });

    json!({
        "date": jour,
        "factures": {
            "impayees": impayees.len(),
            "impayeesTotal": arrondir2(impayees.iter().map(|f| nombre(f, "total")).sum()),
            "enRetard": en_retard.iter().map(|f| json!({
                "numero": texte(f, "numero"),
                "total": nombre(f, "total"),
                "dateEcheance": texte(f, "dateEcheance"),
            })).collect::<Vec<_>>(),
            "emisAnnee": arrondir2(emis_annee),
            "encaisseAnnee": arrondir2(encaisse_annee),
        },
        "journal": {
            "mois": mois,
            "entrees": entrees_mois.len(),
            "minutes": minutes_mois,
        },
        "taches": { "ouvertes": ouvertes.len(), "enRetard": taches_en_retard },
        "prochainesEcheances": echeances(lire, &{
            let mut p = Map::new();
            p.insert("jours".into(), json!("30"));
            p
        })["echeances"].clone(),
        "chronoEnCours": chrono_en_cours,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn donnees_test() -> Map<String, Value> {
        let mut m = Map::new();
        m.insert(
            "factures".into(),
            json!({ "schemaVersion": 1, "factures": [{
                "id": "fac_1", "numero": "2026-01", "mois": "2026-09",
                "dateEmission": "2026-10-01", "dateEcheance": "2026-10-31",
                "total": 1000.0, "montantHT": 1000.0, "statut": "emise",
                "datePaiement": null,
                "prestataire": { "nom": "X", "iban": "FR00 0000" },
                "client": { "societe": "Y" },
                "lignes": [{ "date": "2026-09-02", "axe": "rapports",
                             "intervention": "Rapport", "minutes": 60,
                             "minutesFacturables": 60, "montant": 45.62 }]
            }]}),
        );
        m.insert(
            "journal".into(),
            json!({ "schemaVersion": 1, "entrees": [
                { "id": "ent_1", "date": "2026-09-02", "axe": "rapports",
                  "intervention": "Rapport", "minutes": 60 },
                { "id": "ent_2", "date": "2026-09-30", "axe": "rapports",
                  "intervention": "Reporté", "minutes": 30,
                  "moisFacturation": "2026-10" }
            ]}),
        );
        m
    }

    fn lire_depuis(m: &Map<String, Value>) -> impl Fn(&str) -> Option<Value> + '_ {
        move |nom| m.get(nom).cloned()
    }

    #[test]
    fn refuse_sans_cle_et_les_ecritures() {
        let m = donnees_test();
        let empreinte_cle = empreinte("bonne-cle");
        assert_eq!(traiter("GET", "/v1/resume", None, &empreinte_cle, "0", &lire_depuis(&m)).0, 401);
        assert_eq!(traiter("GET", "/v1/resume", Some("mauvaise"), &empreinte_cle, "0", &lire_depuis(&m)).0, 401);
        assert_eq!(traiter("POST", "/v1/factures", Some("bonne-cle"), &empreinte_cle, "0", &lire_depuis(&m)).0, 405);
        assert_eq!(traiter("DELETE", "/v1/factures/2026-01", Some("bonne-cle"), &empreinte_cle, "0", &lire_depuis(&m)).0, 405);
    }

    #[test]
    fn facture_sans_identites_ni_iban() {
        let m = donnees_test();
        let (statut, corps) = traiter(
            "GET", "/v1/factures/2026-01", Some("k"), &empreinte("k"), "0", &lire_depuis(&m),
        );
        assert_eq!(statut, 200);
        let texte = corps.to_string();
        assert!(!texte.contains("iban"));
        assert!(!texte.contains("prestataire"));
        assert_eq!(corps["numero"], "2026-01");
        assert_eq!(corps["lignes"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn journal_suit_le_mois_de_facturation() {
        let m = donnees_test();
        let (_, sept) = traiter("GET", "/v1/journal?mois=2026-09", Some("k"), &empreinte("k"), "0", &lire_depuis(&m));
        assert_eq!(sept["entrees"].as_array().unwrap().len(), 1);
        let (_, oct) = traiter("GET", "/v1/journal?mois=2026-10", Some("k"), &empreinte("k"), "0", &lire_depuis(&m));
        assert_eq!(oct["entrees"].as_array().unwrap().len(), 1);
        assert_eq!(oct["totalMinutes"], 30.0);
        assert_eq!(
            traiter("GET", "/v1/journal?mois=septembre", Some("k"), &empreinte("k"), "0", &lire_depuis(&m)).0,
            400
        );
    }
}
