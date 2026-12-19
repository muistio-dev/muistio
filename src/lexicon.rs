//! Cross-language query expansion: a small, curated table of words that mean
//! the same thing in English, Finnish and Turkish, and for the most common
//! concepts in German, French, Spanish, Portuguese, Italian, Russian, Chinese
//! and Japanese.
//!
//! A query term that matches a member of a group also searches for every
//! other member, so "VAT" finds a note that only says "ALV" or "KDV", and
//! "invoice" finds "lasku" and "fatura". The group counts as one term for
//! scoring (its IDF is that of the union), so a note does not score higher
//! because it uses two synonyms.
//!
//! Members are stems: `fatura` also matches `faturası`, `lasku` matches
//! `laskun`. A member written with a leading `=` matches only the whole word
//! (`=para` is "money" in Turkish, but `para*` would match "parameter").
//! Members of 3 characters or fewer always match whole words only. Members
//! in Chinese or Japanese are whole words too: a query keeps them whole
//! (see [`cjk_words`]) and searches the phrase of their character pairs.
//! A test keeps any stem from reaching into another group's words.
//!
//! The table is deliberately general vocabulary (business, logistics,
//! software, dates, money) rather than anyone's notes. Words specific to a
//! project belong in that memory's aliases (`muistio remember --alias`).
//! Measured on `eval/synthetic` and `eval/multilingual`; see the README.

use std::sync::LazyLock;

/// Groups of equivalent stems. Keep each group to words a translator would
/// accept as the same concept; a loose group costs precision everywhere.
pub const GROUPS: &[&[&str]] = &[
    // Tax, money, bookkeeping
    &[
        "vat",
        "alv",
        "kdv",
        "arvonlisävero",
        "katma",
        "mehrwertsteuer",
        "=mwst",
        "umsatzsteuer",
        "=tva",
        "=iva",
        "=ндс",
        "增值税",
        "消費税",
    ],
    &[
        "tax",
        "vero",
        "vergi",
        "=steuer",
        "=steuern",
        "=impôt",
        "=impôts",
        "taxe",
        "=impuesto",
        "=impuestos",
        "=imposto",
        "=impostos",
        "=imposta",
        "=imposte",
        "налог",
        "税务",
        "税额",
        "税率",
        "纳税",
        "税金",
        "税額",
    ],
    &[
        "invoice",
        "lasku",
        "fatura",
        "rechnung",
        "facture",
        "factura",
        "fattura",
        "счёт",
        "счет",
        "发票",
        "請求書",
        "請求",
    ],
    &[
        "receipt",
        "kuitti",
        "fiş",
        "quittung",
        "=beleg",
        "=belege",
        "kassenbon",
        "recibo",
        "ricevuta",
        "scontrino",
        "квитанц",
        "=чек",
        "=чека",
        "=чеки",
        "收据",
        "小票",
        "領収書",
        "レシート",
    ],
    &[
        "payment",
        "maksu",
        "ödeme",
        "zahlung",
        "bezahlung",
        "paiement",
        "=pago",
        "=pagos",
        "=pagar",
        "pagament",
        "оплат",
        "платёж",
        "платеж",
        "付款",
        "支付",
        "支払",
        "決済",
    ],
    &[
        "price",
        "hinta",
        "fiyat",
        "preis",
        "=prix",
        "precio",
        "=preço",
        "=preços",
        "prezz",
        "=цена",
        "=цены",
        "=цену",
        "=ценой",
        "=цен",
        "价格",
        "価格",
        "値段",
    ],
    &[
        "discount",
        "alennus",
        "indirim",
        "rabatt",
        "=remise",
        "=remises",
        "réduction",
        "descuento",
        "desconto",
        "sconto",
        "скидк",
        "折扣",
        "优惠",
        "割引",
    ],
    &[
        "money",
        "raha",
        "=para",
        "=geld",
        "=argent",
        "=dinero",
        "=dinheiro",
        "=soldi",
        "=denaro",
        "деньг",
        "=денег",
        "お金",
    ],
    &[
        "amount",
        "summa",
        "tutar",
        "betrag",
        "beträge",
        "montant",
        "=importe",
        "=monto",
        "=montante",
        "=importo",
        "=importi",
        "сумм",
        "金额",
        "金額",
    ],
    &[
        "total",
        "yhteensä",
        "toplam",
        "=gesamt",
        "=summe",
        "итог",
        "合计",
        "总计",
        "合計",
    ],
    &["=cent", "=cents", "sentti", "kuruş"],
    &[
        "currency",
        "valuutta",
        "döviz",
        "birimi",
        "währung",
        "=devise",
        "=devises",
        "=divisa",
        "=moneda",
        "=moeda",
        "=valuta",
        "валют",
        "货币",
        "币种",
        "通貨",
    ],
    &[
        "refund",
        "hyvitys",
        "iade",
        "erstattung",
        "rückerstattung",
        "gutschrift",
        "rembourse",
        "reembolso",
        "rimborso",
        "退款",
        "返金",
    ],
    &[
        "reminder",
        "muistutus",
        "hatırlatma",
        "mahnung",
        "erinnerung",
        "rappel",
        "recordatorio",
        "=lembrete",
        "promemoria",
        "sollecito",
        "напомин",
        "提醒",
        "催款",
        "督促",
        "リマインダー",
    ],
    &[
        "=interest",
        "=interests",
        "korko",
        "faiz",
        "=zins",
        "=zinsen",
        "=intérêt",
        "=intérêts",
        "=interés",
        "=intereses",
        "=juros",
        "=interesse",
        "=interessi",
        "利息",
    ],
    &[
        "bank", "pankki", "banka", "banque", "banco", "banca", "банк", "银行", "銀行",
    ],
    &[
        "account",
        "tili",
        "hesap",
        "=konto",
        "=konten",
        "=compte",
        "=comptes",
        "=conta",
        "=contas",
        "=conto",
        "=conti",
        "аккаунт",
        "账户",
        "账号",
        "口座",
        "アカウント",
    ],
    &[
        "accounting",
        "bookkeeping",
        "kirjanpito",
        "muhasebe",
        "buchhaltung",
        "buchführung",
        "comptabilit",
        "contabilid",
        "contabilit",
        "бухгалтер",
        "会计",
        "记账",
        "会計",
        "簿記",
    ],
    &[
        "expense",
        "kulu",
        "gider",
        "masraf",
        "=ausgaben",
        "=kosten",
        "=dépense",
        "=dépenses",
        "=frais",
        "=gasto",
        "=gastos",
        "=despesa",
        "=despesas",
        "=spesa",
        "=spese",
        "расход",
        "费用",
        "支出",
        "経費",
        "費用",
    ],
    &[
        "income",
        "revenue",
        "=tulo",
        "=tulot",
        "=tulojen",
        "=tuloja",
        "gelir",
        "einnahme",
        "einkommen",
        "=umsatz",
        "=revenu",
        "=revenus",
        "=ingreso",
        "=ingresos",
        "=receita",
        "=receitas",
        "=ricavi",
        "=entrate",
        "доход",
        "收入",
        "収入",
        "売上",
    ],
    &[
        "budget",
        "budjetti",
        "bütçe",
        "presupuesto",
        "orçamento",
        "бюджет",
        "预算",
        "予算",
    ],
    &[
        "salary",
        "payroll",
        "palkka",
        "maaş",
        "bordro",
        "=gehalt",
        "=gehälter",
        "lohnabrechnung",
        "=lohn",
        "=löhne",
        "=salaire",
        "=salaires",
        "=paie",
        "=salario",
        "=salarios",
        "=sueldo",
        "=nómina",
        "=salário",
        "=stipendio",
        "=stipendi",
        "зарплат",
        "工资",
        "薪资",
        "給与",
        "給料",
    ],
    &["audit", "tarkastus", "denetim", "аудит", "审计", "監査"],
    &[
        "quote",
        "tarjous",
        "teklif",
        "=angebot",
        "=angebote",
        "=devis",
        "cotizaci",
        "cotação",
        "preventiv",
        "报价",
        "見積",
    ],
    &[
        "due",
        "eräpäivä",
        "vade",
        "=fällig",
        "fälligkeit",
        "=échéance",
        "vencim",
        "=scadenza",
        "到期",
        "期日",
    ],
    &[
        "company",
        "yritys",
        "şirket",
        "firma",
        "unternehmen",
        "entreprise",
        "société",
        "=empresa",
        "=empresas",
        "=azienda",
        "=aziende",
        "компани",
        "公司",
        "企业",
        "会社",
        "企業",
    ],
    &[
        "customer",
        "asiakas",
        "müşteri",
        "=kunde",
        "=kunden",
        "=clientèle",
        "=cliente",
        "=clientes",
        "=clienti",
        "客户",
        "顧客",
        "お客",
    ],
    &[
        "supplier",
        "vendor",
        "toimittaja",
        "tedarikçi",
        "lieferant",
        "fournisseur",
        "proveedor",
        "fornecedor",
        "fornitor",
        "поставщик",
        "供应商",
        "仕入先",
        "サプライヤー",
    ],
    &[
        "contract",
        "sopimus",
        "sözleşme",
        "vertrag",
        "verträge",
        "contrat",
        "contratt",
        "договор",
        "контракт",
        "合同",
        "合约",
        "契約",
    ],
    &[
        "cancel",
        "peruutus",
        "peruuta",
        "iptal",
        "storn",
        "kündig",
        "annul",
        "отмен",
        "取消",
        "キャンセル",
    ],
    // Logistics, retail, restaurant
    &[
        "order",
        "tilaus",
        "sipariş",
        "bestell",
        "=pedido",
        "=pedidos",
        "=encomenda",
        "=ordine",
        "=ordini",
        "заказ",
        "订单",
        "注文",
    ],
    &[
        "delivery",
        "toimitus",
        "teslimat",
        "lieferung",
        "livraison",
        "entrega",
        "consegn",
        "доставк",
        "配送",
        "送货",
        "配達",
    ],
    &[
        "warehouse",
        "varasto",
        "depo",
        "=lager",
        "lagerhaus",
        "entrepôt",
        "=almacén",
        "=almacenes",
        "armazém",
        "magazzin",
        "склад",
        "仓库",
        "倉庫",
    ],
    &[
        "=stock",
        "=stocks",
        "inventory",
        "inventaario",
        "stok",
        "envanter",
        "=bestand",
        "=bestände",
        "lagerbestand",
        "inventur",
        "inventaire",
        "inventario",
        "=estoque",
        "=scorte",
        "=giacenza",
        "остатк",
        "запас",
        "库存",
        "在庫",
    ],
    &[
        "driver",
        "kuljettaja",
        "sürücü",
        "fahrer",
        "chauffeur",
        "conductor",
        "motorista",
        "водител",
        "司机",
        "運転手",
        "ドライバー",
    ],
    &[
        "truck",
        "lorry",
        "kuorma",
        "rekka",
        "kamyon",
        "=lkw",
        "camion",
        "caminhão",
        "грузовик",
        "卡车",
        "トラック",
    ],
    &[
        "vehicle",
        "ajoneuvo",
        "araç",
        "fahrzeug",
        "vehicul",
        "veicul",
        "veicol",
        "автомобил",
        "车辆",
        "車両",
    ],
    &[
        "fuel",
        "polttoaine",
        "yakıt",
        "kraftstoff",
        "carburant",
        "combustible",
        "combustível",
        "топлив",
        "燃料",
        "燃油",
    ],
    &[
        "route",
        "reitti",
        "rota",
        "güzergah",
        "=ruta",
        "=rutas",
        "маршрут",
        "路线",
        "ルート",
        "経路",
    ],
    &[
        "maintenance",
        "huolto",
        "bakım",
        "wartung",
        "entretien",
        "mantenim",
        "manuten",
        "обслуживан",
        "维护",
        "保养",
        "保守",
        "メンテナンス",
    ],
    &[
        "barcode",
        "viivakoodi",
        "barkod",
        "strichcode",
        "штрихкод",
        "条码",
        "条形码",
        "バーコード",
    ],
    &[
        "=scan",
        "=scans",
        "scann",
        "skannaus",
        "skannaa",
        "tarama",
        "сканир",
        "扫描",
        "スキャン",
    ],
    &["map", "kartta", "harita", "地图", "地図"],
    &[
        "travel",
        "matka",
        "seyahat",
        "=reise",
        "=reisen",
        "=voyage",
        "=viaje",
        "поездк",
        "出差",
        "旅行",
        "出張",
    ],
    &[
        "food", "meal", "ruoka", "yemek", "=essen", "=repas", "=comida", "=еда", "食事",
    ],
    &[
        "restaurant",
        "ravintola",
        "restoran",
        "ресторан",
        "餐厅",
        "レストラン",
    ],
    &[
        "kitchen",
        "keittiö",
        "mutfak",
        "=küche",
        "=cuisine",
        "=cocina",
        "=cozinha",
        "=cucina",
        "кухн",
        "厨房",
        "キッチン",
    ],
    &["menu", "ruokalista", "menü", "меню", "菜单", "メニュー"],
    &[
        "reservation",
        "booking",
        "varaus",
        "rezervasyon",
        "reservier",
        "=reserva",
        "=reservas",
        "бронир",
        "预订",
        "预约",
        "予約",
    ],
    &[
        "campaign",
        "kampanja",
        "kampanya",
        "kampagne",
        "campagne",
        "campaña",
        "campanha",
        "campagna",
        "кампани",
        "活动",
        "キャンペーン",
    ],
    &["=till", "kassa", "kasa", "收银", "レジ"],
    &[
        "=card",
        "=cards",
        "kortti",
        "=kart",
        "=karte",
        "=karten",
        "=carte",
        "=cartes",
        "=tarjeta",
        "=tarjetas",
        "=cartão",
        "=cartões",
        "=carta",
        "=карта",
        "=карты",
        "=карту",
        "=картой",
        "カード",
    ],
    &[
        "alcohol",
        "alkoholi",
        "alkol",
        "алкогол",
        "酒精",
        "アルコール",
    ],
    // People and time
    &[
        "employee",
        "staff",
        "työntekijä",
        "henkilöstö",
        "çalışan",
        "personel",
        "mitarbeiter",
        "angestellt",
        "employe",
        "empleado",
        "funcionari",
        "dipendent",
        "сотрудник",
        "员工",
        "职员",
        "従業員",
        "社員",
    ],
    &[
        "user",
        "käyttäjä",
        "kullanıcı",
        "benutzer",
        "nutzer",
        "utilisateur",
        "usuario",
        "utent",
        "пользовател",
        "用户",
        "ユーザー",
        "利用者",
    ],
    &[
        "shift",
        "vuoro",
        "vardiya",
        "schichtplan",
        "=turno",
        "=turnos",
        "=смена",
        "=смены",
        "=смену",
        "=смене",
        "班次",
        "排班",
        "シフト",
    ],
    &[
        "schedule",
        "aikataulu",
        "çizelge",
        "zeitplan",
        "dienstplan",
        "horaire",
        "horario",
        "orario",
        "расписан",
        "日程",
        "スケジュール",
        "予定",
    ],
    &[
        "=break",
        "=breaks",
        "=rest",
        "tauko",
        "lepo",
        "mola",
        "=pause",
        "=pausen",
        "descanso",
        "=pausa",
        "перерыв",
        "休息",
        "休憩",
    ],
    &[
        "holiday",
        "vacation",
        "loma",
        "tatil",
        "=urlaub",
        "=ferien",
        "=congé",
        "=congés",
        "=vacances",
        "=vacaciones",
        "=férias",
        "=ferie",
        "отпуск",
        "假期",
        "休假",
        "休暇",
        "有給",
    ],
    &[
        "support",
        "asiakaspalvelu",
        "tuki",
        "destek",
        "kundendienst",
        "=assistance",
        "=soporte",
        "=suporte",
        "assistenz",
        "поддержк",
        "客服",
        "サポート",
    ],
    &[
        "=date",
        "=dates",
        "=dated",
        "päivämäärä",
        "tarih",
        "=datum",
        "=fecha",
        "=fechas",
        "=дата",
        "=даты",
        "=дату",
        "日期",
        "日付",
    ],
    &[
        "day",
        "päivä",
        "gün",
        "=jour",
        "=jours",
        "=día",
        "=días",
        "=giorno",
        "=giorni",
        "=день",
        "=дня",
        "=дней",
    ],
    &[
        "=week",
        "=weeks",
        "weekly",
        "viikko",
        "hafta",
        "=woche",
        "=wochen",
        "=semaine",
        "=semaines",
        "=semana",
        "=semanas",
        "settiman",
        "недел",
    ],
    &["weekend", "viikonloppu", "wochenende", "週末", "周末"],
    &[
        "month",
        "kuukausi",
        "=monat",
        "=monate",
        "=mois",
        "=mes",
        "=meses",
        "=mese",
        "=mesi",
        "месяц",
        "月份",
    ],
    &[
        "year",
        "vuosi",
        "yıl",
        "=jahr",
        "=jahre",
        "=année",
        "=années",
        "=año",
        "=años",
        "=ano",
        "=anos",
        "=anno",
        "=anni",
        "=год",
        "=года",
        "年度",
    ],
    &[
        "=time",
        "=times",
        "timing",
        "aika",
        "zaman",
        "=zeit",
        "=heure",
        "=heures",
        "=temps",
        "=hora",
        "=horas",
        "=tiempo",
        "=tempo",
        "=время",
        "=времени",
        "时间",
        "時間",
        "時刻",
    ],
    &[
        "timezone",
        "aikavyöhyke",
        "dilimi",
        "zeitzone",
        "fuseau",
        "时区",
        "タイムゾーン",
    ],
    &[
        "timestamp",
        "aikaleima",
        "damga",
        "zeitstempel",
        "时间戳",
        "タイムスタンプ",
    ],
    &[
        "monday",
        "maanantai",
        "pazartesi",
        "montag",
        "lundi",
        "lunes",
        "lunedì",
        "понедельник",
        "星期一",
        "周一",
        "月曜",
    ],
    &[
        "thursday",
        "torstai",
        "perşembe",
        "donnerstag",
        "jeudi",
        "jueves",
        "giovedì",
        "четверг",
        "星期四",
        "周四",
        "木曜",
    ],
    &[
        "friday",
        "perjantai",
        "cuma",
        "freitag",
        "vendredi",
        "viernes",
        "venerdì",
        "пятниц",
        "星期五",
        "周五",
        "金曜",
    ],
    // Software and operations
    &[
        "deploy",
        "julkaisu",
        "käyttöönotto",
        "dağıtım",
        "yayın",
        "deploi",
        "=desplegar",
        "desplieg",
        "разверт",
        "развёрт",
        "деплой",
        "部署",
        "デプロイ",
    ],
    &["release", "julkaisu", "sürüm", "релиз", "发布", "リリース"],
    &[
        "session",
        "istunto",
        "oturum",
        "sitzung",
        "сесси",
        "会话",
        "セッション",
    ],
    &[
        "decimal",
        "desimaali",
        "ondalık",
        "dezimal",
        "décimal",
        "десятичн",
        "小数",
    ],
    &[
        "=comma",
        "=commas",
        "pilkku",
        "virgül",
        "=komma",
        "=virgule",
        "запят",
        "逗号",
    ],
    &[
        "duration",
        "kesto",
        "=süre",
        "=süresi",
        "=süreyi",
        "=dauer",
        "durée",
        "duración",
        "durata",
        "длительн",
        "期間",
    ],
    &[
        "production",
        "=prod",
        "tuotanto",
        "canlı",
        "produktion",
        "producción",
        "produção",
        "produzione",
        "продакшн",
        "=прод",
        "生产",
        "生产环境",
        "本番",
    ],
    &["staging", "beta"],
    &[
        "server",
        "palvelin",
        "sunucu",
        "serveur",
        "servidor",
        "сервер",
        "服务器",
        "サーバー",
        "サーバ",
    ],
    &[
        "database",
        "=db",
        "tietokanta",
        "veritabanı",
        "datenbank",
        "=bdd",
        "=бд",
        "数据库",
        "データベース",
    ],
    &[
        "=table",
        "=tables",
        "taulu",
        "tablo",
        "=tabelle",
        "=tabellen",
        "=tabla",
        "=tablas",
        "=tabela",
        "=tabella",
        "таблиц",
        "表格",
        "数据表",
        "テーブル",
    ],
    &[
        "migration",
        "migraatio",
        "göç",
        "migraci",
        "migraç",
        "migrazion",
        "миграц",
        "迁移",
        "移行",
        "マイグレーション",
    ],
    &[
        "backup",
        "varmuuskopio",
        "yedek",
        "sicherung",
        "=sauvegarde",
        "=sauvegardes",
        "respaldo",
        "резервн",
        "бэкап",
        "备份",
        "バックアップ",
    ],
    &[
        "restore",
        "palautus",
        "palauta",
        "wiederherstell",
        "=restaurer",
        "=restauration",
        "=restaurar",
        "ripristin",
        "восстанов",
        "恢复",
        "还原",
        "復元",
    ],
    &[
        "log",
        "loki",
        "logla",
        "günlük",
        "=journal",
        "=journaux",
        "=лог",
        "=логи",
        "журнал",
        "日志",
        "ログ",
    ],
    &[
        "error",
        "virhe",
        "hata",
        "=fehler",
        "=erreur",
        "=erreurs",
        "=erro",
        "=erros",
        "=errore",
        "=errori",
        "ошибк",
        "错误",
        "报错",
        "エラー",
    ],
    &[
        "code",
        "koodi",
        "kod",
        "=código",
        "=códigos",
        "=codice",
        "=codici",
        "=код",
        "=кода",
        "=коде",
        "代码",
        "コード",
    ],
    &[
        "translation",
        "käännös",
        "çeviri",
        "übersetz",
        "traduc",
        "traduz",
        "перевод",
        "翻译",
        "翻訳",
    ],
    &[
        "language",
        "kieli",
        "dil",
        "=sprache",
        "=sprachen",
        "=langue",
        "=langues",
        "=idioma",
        "=idiomas",
        "=lenguaje",
        "=língua",
        "=lingua",
        "=lingue",
        "язык",
        "语言",
        "言語",
    ],
    &[
        "english",
        "englanti",
        "ingilizce",
        "englisch",
        "anglais",
        "inglés",
        "inglês",
        "inglese",
        "английск",
        "英语",
        "英語",
    ],
    &[
        "finnish",
        "suomi",
        "fince",
        "finnisch",
        "finnois",
        "finlandés",
        "finlandês",
        "finlandese",
        "финск",
        "芬兰语",
        "フィンランド語",
    ],
    &[
        "turkish",
        "turkki",
        "türkçe",
        "türkisch",
        "turc",
        "турецк",
        "土耳其语",
        "トルコ語",
    ],
    &[
        "password",
        "salasana",
        "parola",
        "şifre",
        "passwort",
        "kennwort",
        "=mdp",
        "contraseña",
        "=senha",
        "=senhas",
        "парол",
        "密码",
        "パスワード",
    ],
    &[
        "key",
        "avain",
        "anahtar",
        "schlüssel",
        "=clé",
        "=clés",
        "=clave",
        "=claves",
        "=chave",
        "=chaves",
        "=chiave",
        "=chiavi",
        "ключ",
        "密钥",
        "キー",
    ],
    &[
        "secret",
        "salaisuus",
        "gizli",
        "geheim",
        "секрет",
        "机密",
        "シークレット",
    ],
    &[
        "encrypt",
        "salaus",
        "salattu",
        "şifreli",
        "şifrele",
        "verschlüssel",
        "chiffrem",
        "=chiffrer",
        "=chiffrée",
        "cifrad",
        "crittograf",
        "шифр",
        "加密",
        "暗号",
    ],
    &[
        "security",
        "tietoturva",
        "güvenlik",
        "sicherheit",
        "securit",
        "seguridad",
        "segurança",
        "sicurezza",
        "безопасност",
        "安全",
        "セキュリティ",
    ],
    &[
        "permission",
        "käyttöoikeus",
        "oikeus",
        "yetki",
        "berechtigung",
        "=permiso",
        "=permisos",
        "permiss",
        "permess",
        "=доступ",
        "=доступа",
        "权限",
        "権限",
    ],
    &[
        "login",
        "kirjautuminen",
        "giriş",
        "anmeld",
        "=вход",
        "авториз",
        "登录",
        "ログイン",
    ],
    &[
        "delete",
        "erase",
        "poista",
        "silme",
        "=sil",
        "lösch",
        "supprim",
        "elimin",
        "=excluir",
        "удалит",
        "удалени",
        "删除",
        "削除",
    ],
    &[
        "privacy",
        "gdpr",
        "tietosuoja",
        "kvkk",
        "datenschutz",
        "confidentialit",
        "=rgpd",
        "privacidad",
        "конфиденциальн",
        "隐私",
        "プライバシー",
        "個人情報",
    ],
    &[
        "offline",
        "verkoton",
        "çevrimdışı",
        "офлайн",
        "离线",
        "オフライン",
    ],
    &[
        "online",
        "verkossa",
        "çevrimiçi",
        "онлайн",
        "在线",
        "オンライン",
    ],
    &[
        "notification",
        "ilmoitus",
        "bildirim",
        "benachrichtig",
        "notificac",
        "=notifica",
        "notifich",
        "уведомлен",
        "通知",
    ],
    &[
        "message",
        "viesti",
        "mesaj",
        "=nachricht",
        "=nachrichten",
        "=mensaje",
        "=mensajes",
        "=mensagem",
        "=mensagens",
        "messagg",
        "сообщени",
        "消息",
        "メッセージ",
    ],
    &[
        "address",
        "osoite",
        "adres",
        "=dirección",
        "=direcciones",
        "endereço",
        "indirizz",
        "адрес",
        "地址",
        "住所",
        "アドレス",
    ],
    &[
        "phone",
        "puhelin",
        "telefon",
        "telephon",
        "téléphone",
        "телефон",
        "电话",
        "手机",
        "電話",
    ],
    &[
        "email",
        "sähköposti",
        "eposta",
        "courriel",
        "=correo",
        "=correio",
        "=почта",
        "=почты",
        "邮件",
        "邮箱",
        "メール",
    ],
    &[
        "photo",
        "image",
        "kuva",
        "fotoğraf",
        "resim",
        "=foto",
        "=fotos",
        "=bild",
        "=bilder",
        "фото",
        "照片",
        "图片",
        "写真",
        "画像",
    ],
    &[
        "signature",
        "allekirjoitus",
        "imza",
        "unterschrift",
        "=подпись",
        "=подписи",
        "подписан",
        "签名",
        "签字",
        "署名",
    ],
    &[
        "document",
        "asiakirja",
        "dokumentti",
        "belge",
        "dokument",
        "документ",
        "文档",
        "文書",
        "ドキュメント",
    ],
    &[
        "report",
        "raportti",
        "rapor",
        "bericht",
        "=informe",
        "=informes",
        "relatório",
        "отчёт",
        "отчет",
        "报告",
        "报表",
        "レポート",
        "報告",
    ],
    &[
        "printer",
        "print",
        "tulostin",
        "tulosta",
        "yazıcı",
        "druck",
        "imprim",
        "impresor",
        "impressor",
        "stampa",
        "принтер",
        "печат",
        "打印",
        "印刷",
        "プリンター",
    ],
    &[
        "screen",
        "näyttö",
        "ekran",
        "bildschirm",
        "=écran",
        "=pantalla",
        "=tela",
        "scherm",
        "экран",
        "屏幕",
        "界面",
        "画面",
    ],
    &[
        "page",
        "sivu",
        "sayfa",
        "=seite",
        "=seiten",
        "=pagina",
        "=paginas",
        "=pagine",
        "=página",
        "=páginas",
        "страниц",
        "页面",
        "ページ",
    ],
    &[
        "button",
        "painike",
        "buton",
        "=bouton",
        "=boutons",
        "=botón",
        "=botones",
        "=botão",
        "=pulsante",
        "кнопк",
        "按钮",
        "ボタン",
    ],
    &[
        "mobile",
        "mobiili",
        "mobil",
        "=móvil",
        "=celular",
        "=cellulare",
        "мобильн",
        "移动端",
        "モバイル",
        "スマホ",
    ],
    &[
        "app",
        "application",
        "sovellus",
        "uygulama",
        "anwendung",
        "aplicaci",
        "aplicativ",
        "applicazion",
        "приложени",
        "应用",
        "アプリ",
        "アプリケーション",
    ],
    &[
        "file",
        "tiedosto",
        "dosya",
        "=datei",
        "=dateien",
        "=fichier",
        "=fichiers",
        "=archivo",
        "=archivos",
        "=arquivo",
        "=arquivos",
        "файл",
        "文件",
        "ファイル",
    ],
    &[
        "folder",
        "directory",
        "kansio",
        "hakemisto",
        "klasör",
        "dizin",
        "=ordner",
        "verzeichnis",
        "=dossier",
        "=répertoire",
        "=carpeta",
        "=cartella",
        "папк",
        "文件夹",
        "目录",
        "フォルダ",
        "ディレクトリ",
    ],
    &[
        "=name",
        "=names",
        "nimi",
        "isim",
        "=nom",
        "=noms",
        "=nombre",
        "=nombres",
        "=nome",
        "=nomes",
        "=имя",
        "=имени",
        "назван",
        "名称",
        "名字",
        "名前",
    ],
    &[
        "number",
        "numero",
        "numara",
        "nummer",
        "номер",
        "编号",
        "号码",
        "番号",
    ],
    &[
        "format",
        "muoto",
        "biçim",
        "формат",
        "格式",
        "形式",
        "フォーマット",
    ],
    &[
        "rule",
        "sääntö",
        "kural",
        "=regel",
        "=regeln",
        "=règle",
        "=règles",
        "=regla",
        "=reglas",
        "=regra",
        "=regras",
        "=regola",
        "=regole",
        "=правило",
        "=правила",
        "=правил",
        "规则",
        "ルール",
        "規則",
    ],
    &[
        "decision",
        "päätös",
        "karar",
        "entscheid",
        "decisão",
        "决定",
        "决策",
        "決定",
    ],
    &[
        "country",
        "ülke",
        "=pays",
        "=país",
        "=paese",
        "=paesi",
        "=страна",
        "=страны",
        "=стране",
        "=страну",
        "国家",
    ],
    &["test", "testi", "prueba", "тест", "测试", "テスト"],
];

/// Lowercase and strip the diacritics used by English, Finnish and Turkish
/// (and the common Latin ones), so `Müşteri` and `musteri` compare equal.
/// Dotless `ı` becomes `i` too.
pub fn fold(s: &str) -> String {
    fold_fts(s).replace('ı', "i")
}

/// Fold as SQLite FTS5 (`unicode61 remove_diacritics 2`) does: like [`fold`],
/// but dotless `ı` has no diacritic to remove and stays `ı`. The table is
/// SQLite's own for Latin and Greek letters (a test compares every letter of
/// those blocks and Cyrillic with the tokenizer): it removes accents, but
/// leaves letters that are not an accented form (`ø`, `æ`, `ł`, `đ`) and
/// Cyrillic `й` and `ё` as they are.
pub fn fold_fts(s: &str) -> String {
    s.chars()
        .flat_map(char::to_lowercase)
        // `İ` lowercases to `i` + U+0307 (combining dot above).
        .filter(|&c| c != '\u{307}')
        .map(|c| match c {
            'à' | 'á' | 'â' | 'ã' | 'ä' | 'å' | 'ā' | 'ă' | 'ą' | 'ǎ' | 'ǟ' | 'ǻ' | 'ȁ' | 'ȃ'
            | 'ȧ' | 'ḁ' | 'ạ' | 'ả' | 'ấ' | 'ầ' | 'ẩ' | 'ẫ' | 'ậ' | 'ắ' | 'ằ' | 'ẳ' | 'ẵ' | 'ặ' => {
                'a'
            }
            'ḃ' | 'ḅ' | 'ḇ' => 'b',
            'ç' | 'ć' | 'ĉ' | 'ċ' | 'č' | 'ḉ' => 'c',
            'ď' | 'ḋ' | 'ḍ' | 'ḏ' | 'ḑ' | 'ḓ' => 'd',
            'è' | 'é' | 'ê' | 'ë' | 'ē' | 'ĕ' | 'ė' | 'ę' | 'ě' | 'ȅ' | 'ȇ' | 'ȩ' | 'ḕ' | 'ḗ'
            | 'ḙ' | 'ḛ' | 'ḝ' | 'ẹ' | 'ẻ' | 'ẽ' | 'ế' | 'ề' | 'ể' | 'ễ' | 'ệ' => {
                'e'
            }
            'ḟ' => 'f',
            'ĝ' | 'ğ' | 'ġ' | 'ģ' | 'ǧ' | 'ǵ' | 'ḡ' => 'g',
            'ĥ' | 'ȟ' | 'ḣ' | 'ḥ' | 'ḧ' | 'ḩ' | 'ḫ' | 'ẖ' => 'h',
            'ì' | 'í' | 'î' | 'ï' | 'ĩ' | 'ī' | 'ĭ' | 'į' | 'ǐ' | 'ȉ' | 'ȋ' | 'ḭ' | 'ḯ' | 'ỉ'
            | 'ị' => 'i',
            'ĵ' | 'ǰ' => 'j',
            'ķ' | 'ǩ' | 'ḱ' | 'ḳ' | 'ḵ' => 'k',
            'ĺ' | 'ļ' | 'ľ' | 'ḷ' | 'ḹ' | 'ḻ' | 'ḽ' => 'l',
            'ḿ' | 'ṁ' | 'ṃ' => 'm',
            'ñ' | 'ń' | 'ņ' | 'ň' | 'ǹ' | 'ṅ' | 'ṇ' | 'ṉ' | 'ṋ' => 'n',
            'ò' | 'ó' | 'ô' | 'õ' | 'ö' | 'ō' | 'ŏ' | 'ő' | 'ơ' | 'ǒ' | 'ǫ' | 'ǭ' | 'ȍ' | 'ȏ'
            | 'ȫ' | 'ȭ' | 'ȯ' | 'ȱ' | 'ṍ' | 'ṏ' | 'ṑ' | 'ṓ' | 'ọ' | 'ỏ' | 'ố' | 'ồ' | 'ổ' | 'ỗ'
            | 'ộ' | 'ớ' | 'ờ' | 'ở' | 'ỡ' | 'ợ' => 'o',
            'ṕ' | 'ṗ' => 'p',
            'ŕ' | 'ŗ' | 'ř' | 'ȑ' | 'ȓ' | 'ṙ' | 'ṛ' | 'ṝ' | 'ṟ' => 'r',
            'ś' | 'ŝ' | 'ş' | 'š' | 'ſ' | 'ș' | 'ṡ' | 'ṣ' | 'ṥ' | 'ṧ' | 'ṩ' | 'ẛ' => {
                's'
            }
            'ţ' | 'ť' | 'ț' | 'ṫ' | 'ṭ' | 'ṯ' | 'ṱ' | 'ẗ' => 't',
            'ù' | 'ú' | 'û' | 'ü' | 'ũ' | 'ū' | 'ŭ' | 'ů' | 'ű' | 'ų' | 'ư' | 'ǔ' | 'ǖ' | 'ǘ'
            | 'ǚ' | 'ǜ' | 'ȕ' | 'ȗ' | 'ṳ' | 'ṵ' | 'ṷ' | 'ṹ' | 'ṻ' | 'ụ' | 'ủ' | 'ứ' | 'ừ' | 'ử'
            | 'ữ' | 'ự' => 'u',
            'ṽ' | 'ṿ' => 'v',
            'ŵ' | 'ẁ' | 'ẃ' | 'ẅ' | 'ẇ' | 'ẉ' | 'ẘ' => 'w',
            'ẋ' | 'ẍ' => 'x',
            'ý' | 'ÿ' | 'ŷ' | 'ȳ' | 'ẏ' | 'ẙ' | 'ỳ' | 'ỵ' | 'ỷ' | 'ỹ' => 'y',
            'ź' | 'ż' | 'ž' | 'ẑ' | 'ẓ' | 'ẕ' => 'z',
            'ϐ' => 'β',
            'ϵ' => 'ε',
            'ϑ' => 'θ',
            'ϰ' => 'κ',
            'ϖ' => 'π',
            'ϱ' => 'ρ',
            'ς' => 'σ',
            'ϕ' => 'φ',
            other => other,
        })
        .collect()
}

/// One member of a group: its folded text and whether it matches only the
/// whole word.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Member<'a> {
    pub text: &'a str,
    pub exact: bool,
}

fn member(raw: &str) -> Member<'_> {
    match raw.strip_prefix('=') {
        Some(t) => Member {
            text: t,
            exact: true,
        },
        None => Member {
            text: raw,
            exact: raw.chars().count() <= 3,
        },
    }
}
/// Indexes of the groups a query term belongs to.
pub fn groups_of(term: &str) -> Vec<usize> {
    let t = fold(term);
    FOLDED
        .iter()
        .enumerate()
        .filter(|(_, g)| {
            g.iter().any(|(stem, exact)| {
                if *exact {
                    t == *stem
                } else {
                    t.starts_with(stem.as_str())
                }
            })
        })
        .map(|(i, _)| i)
        .collect()
}

/// A closed compound read as two lexicon words: `datenbankmigration` as
/// `datenbank` and `migration`, `tietokantamigraatio` as `tietokanta` and
/// `migraatio`. `None` when there is no such reading.
///
/// The head must be a lexicon word with at most two letters of ending (which
/// covers a German linking `s`), the tail must start with one,
/// both 4 characters or more, naming different groups; the longest head
/// wins. Both must be named by a stem, not by a member that matches only
/// as a whole word: those are the short, generic ones (`name`, `time`,
/// `date`, `table`), and `filename` or `datetime` read as two concepts
/// would let a prompt about one find every note titled with the other. A word that is itself a lexicon word with a short ending
/// (`aikataulu`, `asiakaspalvelu`) is not split, nor is text in Chinese or
/// Japanese, which has pairs of its own.
pub fn split_compound(word: &str) -> Option<(String, String)> {
    let w = fold(word);
    let chars: Vec<char> = w.chars().collect();
    let n = chars.len();
    if n < 8
        || !chars
            .iter()
            .all(|c| c.is_alphabetic() && !crate::cjk::is_cjk(*c))
    {
        return None;
    }
    // Groups naming `part`, each with the longest member that does; with
    // `stems`, only members that match as a prefix count. One table lookup
    // per prefix of `part`, not a pass over every member.
    let named = |part: &str, stems: bool| -> Vec<(usize, usize)> {
        let mut out: Vec<(usize, usize)> = Vec::new();
        let ends = part
            .char_indices()
            .map(|(i, _)| i)
            .skip(1)
            .chain(std::iter::once(part.len()));
        for (len, end) in ends.enumerate() {
            let prefix = &part[..end];
            for &(g, exact) in BY_TEXT.get(prefix).map(Vec::as_slice).unwrap_or(&[]) {
                if exact && (stems || end != part.len()) {
                    continue;
                }
                match out.iter_mut().find(|(og, _)| *og == g) {
                    Some(entry) => entry.1 = len + 1,
                    None => out.push((g, len + 1)),
                }
            }
        }
        out
    };
    if named(&w, false).iter().any(|&(_, len)| n - len <= 3) {
        return None;
    }
    let head_groups = |head: &str| -> Vec<usize> {
        let len = head.chars().count();
        named(head, true)
            .into_iter()
            .filter(|&(_, m)| len - m <= 2)
            .map(|(g, _)| g)
            .collect()
    };
    for cut in (4..=n - 4).rev() {
        let head: String = chars[..cut].iter().collect();
        let tail: String = chars[cut..].iter().collect();
        let tail_groups: Vec<usize> = named(&tail, true).into_iter().map(|(g, _)| g).collect();
        if tail_groups.is_empty() {
            continue;
        }
        let groups = head_groups(&head);
        if !groups.is_empty() && groups.iter().all(|g| !tail_groups.contains(g)) {
            return Some((head, tail));
        }
    }
    None
}

/// Every folded member text with the groups it is in: (group, exact).
static BY_TEXT: LazyLock<std::collections::HashMap<String, Vec<(usize, bool)>>> =
    LazyLock::new(|| {
        let mut map: std::collections::HashMap<String, Vec<(usize, bool)>> =
            std::collections::HashMap::new();
        for (g, members) in FOLDED.iter().enumerate() {
            for (text, exact) in members {
                map.entry(text.clone()).or_default().push((g, *exact));
            }
        }
        map
    });

/// [`GROUPS`] with each member folded once: (folded text, exact).
static FOLDED: LazyLock<Vec<Vec<(String, bool)>>> = LazyLock::new(|| {
    GROUPS
        .iter()
        .map(|g| {
            g.iter()
                .map(|raw| {
                    let m = member(raw);
                    (fold(m.text), m.exact)
                })
                .collect()
        })
        .collect()
});

/// The members written in Chinese or Japanese (two characters or more),
/// longest first: a query's CJK runs are searched for them before the rest
/// is split into pairs, so they stay whole and name their group.
pub fn cjk_words() -> &'static [String] {
    static WORDS: LazyLock<Vec<String>> = LazyLock::new(|| {
        let mut words: Vec<String> = FOLDED
            .iter()
            .flatten()
            .map(|(w, _)| w.clone())
            .filter(|w| w.chars().count() >= 2 && w.chars().all(crate::cjk::is_cjk))
            .collect();
        words.sort_by(|a, b| b.chars().count().cmp(&a.chars().count()).then(a.cmp(b)));
        words.dedup();
        words
    });
    &WORDS
}

/// Every member of the given groups, without duplicates, in table order.
pub fn members(groups: &[usize]) -> Vec<Member<'static>> {
    let mut out: Vec<Member<'static>> = Vec::new();
    let mut seen: Vec<&str> = Vec::new();
    for &g in groups {
        for (raw, (folded, _)) in GROUPS[g].iter().zip(&FOLDED[g]) {
            if !seen.contains(&folded.as_str()) {
                seen.push(folded);
                out.push(member(raw));
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fold_handles_finnish_and_turkish_letters() {
        assert_eq!(fold("Müşteri ÇEVRİMDIŞI päivä"), "musteri cevrimdisi paiva");
    }

    #[test]
    fn terms_find_their_groups_by_stem() {
        let vat = groups_of("VAT");
        assert_eq!(vat.len(), 1);
        let words: Vec<&str> = members(&vat).iter().map(|m| m.text).collect();
        assert!(
            words.contains(&"alv") && words.contains(&"kdv"),
            "{words:?}"
        );
        assert_eq!(groups_of("faturası"), groups_of("invoices"));
        assert_eq!(groups_of("laskun"), groups_of("invoice"));
        assert!(
            groups_of("parameter").is_empty(),
            "=para matches whole words only"
        );
        assert!(groups_of("vatten").is_empty(), "short members are exact");
        assert!(groups_of("zebra").is_empty());
    }

    #[test]
    fn major_languages_name_the_same_groups() {
        let invoice = groups_of("invoice");
        for w in [
            "Rechnung",
            "facture",
            "factura",
            "fattura",
            "счёт",
            "счет",
            "发票",
            "請求書",
        ] {
            assert_eq!(groups_of(w), invoice, "{w}");
        }
        for (a, b) in [
            ("oturumu", "session"),
            ("ondalık", "decimals"),
            ("virgülle", "comma"),
            ("süresi", "duration"),
        ] {
            assert_eq!(groups_of(a), groups_of(b), "{a}");
            assert!(!groups_of(a).is_empty(), "{a}");
        }
        for w in ["sürekli", "süreç", "command", "commander", "dauerhaft"] {
            assert!(groups_of(w).is_empty(), "{w}");
        }
        let database = groups_of("database");
        for w in ["Datenbank", "数据库", "データベース", "db"] {
            assert_eq!(groups_of(w), database, "{w}");
        }
        // Stems that used to reach into unrelated words.
        assert!(!groups_of("datenbank").contains(&groups_of("date")[0]));
        assert!(groups_of("interesting").is_empty());
        assert!(groups_of("centralized").is_empty());
        assert_eq!(groups_of("restaurant"), groups_of("ravintola"));
        assert!(groups_of("tulostin") == groups_of("printer"));
        assert!(groups_of("namespace").is_empty());
        // Everyday words that a stem used to catch.
        for w in [
            "правильно",
            "подписка",
            "bestanden",
            "Bestandteil",
            "Ausgabe",
            "commande",
            "chiffre",
            "rapport",
            "reçu",
            "relance",
            "cuenta",
            "almacenar",
            "informed",
            "handy",
            "Lagerfeuer",
            "desplegable",
            "percorso",
            "решение",
        ] {
            assert!(groups_of(w).is_empty(), "{w}: {:?}", groups_of(w));
        }
    }

    #[test]
    fn closed_compounds_split_into_two_lexicon_words_and_nothing_else_does() {
        let split = |w: &str| split_compound(w).map(|(h, t)| format!("{h}+{t}"));
        for (word, parts) in [
            ("Datenbankmigration", "datenbank+migration"),
            ("Datenbankmigrationen", "datenbank+migrationen"),
            ("tietokantamigraatio", "tietokanta+migraatio"),
            ("Rechnungserinnerung", "rechnungs+erinnerung"),
            ("backupschedule", "backup+schedule"),
            ("rahasummat", "raha+summat"),
        ] {
            assert_eq!(split(word).as_deref(), Some(parts), "{word}");
        }
        for word in [
            // Lexicon words themselves, with or without an ending.
            "aikataulu",
            "asiakaspalvelu",
            "paivamaara",
            "Datenbanken",
            // English closed compounds that are one word.
            "database",
            "password",
            "passwords",
            "timestamp",
            "dashboard",
            "workflow",
            "restaurant",
            // A part named only by a whole-word member: too generic.
            "filename",
            "username",
            "datetime",
            "pricetable",
            "datemigration",
            // A head with more than two letters past its lexicon word.
            "travelersfile",
            // Too short, not letters, or Chinese and Japanese.
            "testcase",
            "invoice2024reminder",
            "データベースのバックアップ",
        ] {
            assert_eq!(split(word), None, "{word}");
        }
    }

    #[test]
    fn a_member_does_not_reach_into_another_group() {
        // A stem that begins a member of another group pulls that group's
        // words into every query that uses it (`rest*` found "restaurant").
        // Allowed: a word and its own compounds.
        let allowed = [
            ("account", "accounting"),
            ("asiakas", "asiakaspalvelu"),
            ("ruoka", "ruokalista"),
            ("paiva", "paivamaara"),
            ("aika", "aikataulu"),
            ("aika", "aikavyohyke"),
            ("aika", "aikaleima"),
            ("julkaisu", "julkaisu"),
            ("sifre", "sifreli"),
            ("sifre", "sifrele"),
        ];
        let mut found = Vec::new();
        for (i, g) in FOLDED.iter().enumerate() {
            for (stem, exact) in g {
                for (j, h) in FOLDED.iter().enumerate() {
                    for (other, _) in h {
                        let reaches = if *exact {
                            other == stem
                        } else {
                            other.starts_with(stem.as_str())
                        };
                        if i != j && reaches && !allowed.contains(&(stem.as_str(), other.as_str()))
                        {
                            found.push(format!("{stem} ({}) -> {other} ({})", g[0].0, h[0].0));
                        }
                    }
                }
            }
        }
        assert!(found.is_empty(), "{found:#?}");
    }

    #[test]
    fn the_table_has_no_empty_or_duplicate_groups() {
        for g in GROUPS {
            assert!(g.len() >= 2, "{g:?}");
            for m in *g {
                assert_eq!(fold(m), fold(m).trim(), "{m}");
                assert!(!m.contains(' '), "members are single words: {m}");
            }
        }
    }
}
