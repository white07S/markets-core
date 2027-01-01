//! The figures served, and the reported tags that state them, by taxonomy.

/// What a metric is counted in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Measure {
    /// The company's reporting currency.
    Currency,
    /// The reporting currency per share.
    PerShare,
    /// Shares.
    Shares,
}

/// A figure served.
#[derive(Debug, Clone, Copy)]
pub struct Metric {
    /// Its name in the API.
    pub name: &'static str,
    /// The statement it belongs to.
    pub statement: &'static str,
    /// Measured at a date rather than over a period.
    pub instant: bool,
    /// Whether the quarters of a year add up to it.
    pub additive: bool,
    /// What it is counted in.
    pub measure: Measure,
    /// What it is.
    pub description: &'static str,
    /// Tags by tier, as [`crate::normalize`] uses them. A tag without a prefix is `us-gaap`'s;
    /// `ifrs:` and `dei:` name the others.
    pub tiers: &'static [&'static [&'static str]],
    /// Set where the first tier is a total and later tiers may state only a part of it: the
    /// `us-gaap` tags beside which a later tier is never the total.
    pub parts_beside: Option<&'static [&'static str]>,
}

impl Metric {
    /// Each tag as (taxonomy, tag, tier, priority), tiers from 1.
    pub fn tags(&self) -> impl Iterator<Item = (&'static str, &'static str, u8, u8)> {
        (1_u8..).zip(self.tiers).flat_map(|(tier, tags)| {
            (0_u8..).zip(*tags).map(move |(priority, tag)| {
                let (taxonomy, tag) = match tag.split_once(':') {
                    Some(("ifrs", tag)) => ("ifrs-full", tag),
                    Some((taxonomy, tag)) => (taxonomy, tag),
                    None => ("us-gaap", *tag),
                };
                (taxonomy, tag, tier, priority)
            })
        })
    }
}

const fn flow(
    name: &'static str,
    statement: &'static str,
    description: &'static str,
    tiers: &'static [&'static [&'static str]],
) -> Metric {
    Metric {
        name,
        statement,
        instant: false,
        additive: true,
        measure: Measure::Currency,
        description,
        tiers,
        parts_beside: None,
    }
}

const fn balance(
    name: &'static str,
    description: &'static str,
    tiers: &'static [&'static [&'static str]],
) -> Metric {
    Metric {
        name,
        statement: "balance",
        instant: true,
        additive: false,
        measure: Measure::Currency,
        description,
        tiers,
        parts_beside: None,
    }
}

const fn average(
    name: &'static str,
    statement: &'static str,
    measure: Measure,
    description: &'static str,
    tiers: &'static [&'static [&'static str]],
) -> Metric {
    Metric {
        name,
        statement,
        instant: false,
        additive: false,
        measure,
        description,
        tiers,
        parts_beside: None,
    }
}

/// Every metric, in the order served.
pub const METRICS: &[Metric] = &[
    Metric {
        // A bank's contract revenue is its fees; its total is not stated under one tag.
        parts_beside: Some(&["InterestAndDividendIncomeOperating"]),
        ..flow(
            "revenue",
            "income",
            "Total revenue; for a bank, net of interest expense.",
            &[
                &["Revenues", "RevenuesNetOfInterestExpense", "ifrs:Revenue"],
                &[
                    "RevenueFromContractWithCustomerExcludingAssessedTax",
                    "RevenueFromContractWithCustomerIncludingAssessedTax",
                    "SalesRevenueNet",
                    "ifrs:RevenueFromContractsWithCustomers",
                ],
            ],
        )
    },
    flow(
        "net_interest_income",
        "income",
        "Interest income less interest expense, before credit losses: a bank's main line, where it states no total revenue.",
        &[&["InterestIncomeExpenseNet", "ifrs:InterestRevenueExpense"]],
    ),
    flow(
        "noninterest_income",
        "income",
        "A bank's income other than interest: fees, trading, sales of loans.",
        &[&["NoninterestIncome"]],
    ),
    flow(
        "cost_of_revenue",
        "income",
        "Cost of goods and services sold.",
        &[
            &["CostOfRevenue", "ifrs:CostOfSales"],
            &["CostOfGoodsAndServicesSold", "CostOfGoodsSold"],
        ],
    ),
    flow(
        "gross_profit",
        "income",
        "Revenue less its cost, as the company states it.",
        &[&["GrossProfit", "ifrs:GrossProfit"]],
    ),
    flow(
        "research_and_development",
        "income",
        "Research and development expense.",
        &[
            &[
                "ResearchAndDevelopmentExpense",
                "ifrs:ResearchAndDevelopmentExpense",
            ],
            &["ResearchAndDevelopmentExpenseExcludingAcquiredInProcessCost"],
        ],
    ),
    flow(
        "selling_general_administrative",
        "income",
        "Selling, general and administrative expense.",
        &[&[
            "SellingGeneralAndAdministrativeExpense",
            "ifrs:SellingGeneralAndAdministrativeExpense",
        ]],
    ),
    flow(
        "operating_income",
        "income",
        "Profit or loss from operations.",
        &[&["OperatingIncomeLoss", "ifrs:ProfitLossFromOperatingActivities"]],
    ),
    flow(
        "interest_expense",
        "income",
        "Interest expense.",
        &[
            &["InterestExpense", "ifrs:InterestExpense"],
            &["InterestExpenseNonoperating"],
        ],
    ),
    flow(
        "income_tax",
        "income",
        "Income tax expense, negative for a benefit.",
        &[&[
            "IncomeTaxExpenseBenefit",
            "ifrs:IncomeTaxExpenseContinuingOperations",
        ]],
    ),
    flow(
        "net_income",
        "income",
        "Profit or loss of the company's owners; including minorities only where no other is stated.",
        &[
            &["NetIncomeLoss", "ifrs:ProfitLossAttributableToOwnersOfParent"],
            &["ProfitLoss", "ifrs:ProfitLoss"],
        ],
    ),
    average(
        "eps_basic",
        "per_share",
        Measure::PerShare,
        "Basic earnings per share as filed, not adjusted for later splits.",
        &[
            &["EarningsPerShareBasic", "ifrs:BasicEarningsLossPerShare"],
            &["EarningsPerShareBasicAndDiluted"],
        ],
    ),
    average(
        "eps_diluted",
        "per_share",
        Measure::PerShare,
        "Diluted earnings per share as filed, not adjusted for later splits.",
        &[
            &["EarningsPerShareDiluted", "ifrs:DilutedEarningsLossPerShare"],
            &["EarningsPerShareBasicAndDiluted"],
        ],
    ),
    average(
        "shares_basic",
        "shares",
        Measure::Shares,
        "Weighted average basic shares.",
        &[&[
            "WeightedAverageNumberOfSharesOutstandingBasic",
            "ifrs:WeightedAverageShares",
        ]],
    ),
    average(
        "shares_diluted",
        "shares",
        Measure::Shares,
        "Weighted average diluted shares.",
        &[&[
            "WeightedAverageNumberOfDilutedSharesOutstanding",
            "ifrs:AdjustedWeightedAverageShares",
        ]],
    ),
    flow(
        "operating_cash_flow",
        "cash_flow",
        "Cash from operations.",
        &[&[
            "NetCashProvidedByUsedInOperatingActivities",
            "NetCashProvidedByUsedInOperatingActivitiesContinuingOperations",
            "ifrs:CashFlowsFromUsedInOperatingActivities",
        ]],
    ),
    flow(
        "investing_cash_flow",
        "cash_flow",
        "Cash from investing.",
        &[&[
            "NetCashProvidedByUsedInInvestingActivities",
            "NetCashProvidedByUsedInInvestingActivitiesContinuingOperations",
            "ifrs:CashFlowsFromUsedInInvestingActivities",
        ]],
    ),
    flow(
        "financing_cash_flow",
        "cash_flow",
        "Cash from financing.",
        &[&[
            "NetCashProvidedByUsedInFinancingActivities",
            "NetCashProvidedByUsedInFinancingActivitiesContinuingOperations",
            "ifrs:CashFlowsFromUsedInFinancingActivities",
        ]],
    ),
    flow(
        "capex",
        "cash_flow",
        "Cash paid for property, plant and equipment; positive is money spent.",
        &[&[
            "PaymentsToAcquirePropertyPlantAndEquipment",
            "PaymentsToAcquireProductiveAssets",
            "ifrs:PurchaseOfPropertyPlantAndEquipmentClassifiedAsInvestingActivities",
        ]],
    ),
    flow(
        "depreciation_amortization",
        "cash_flow",
        "Depreciation and amortisation in the cash flow statement.",
        &[
            &[
                "DepreciationDepletionAndAmortization",
                "ifrs:AdjustmentsForDepreciationAndAmortisationExpense",
            ],
            &[
                "DepreciationAmortizationAndAccretionNet",
                "DepreciationAndAmortization",
            ],
        ],
    ),
    flow(
        "stock_compensation",
        "cash_flow",
        "Share-based compensation added back in the cash flow statement.",
        &[&["ShareBasedCompensation", "ifrs:AdjustmentsForSharebasedPayments"]],
    ),
    flow(
        "dividends_paid",
        "cash_flow",
        "Cash dividends paid.",
        &[
            &[
                "PaymentsOfDividends",
                "ifrs:DividendsPaidClassifiedAsFinancingActivities",
            ],
            &["PaymentsOfDividendsCommonStock"],
        ],
    ),
    flow(
        "share_repurchases",
        "cash_flow",
        "Cash paid to buy back common shares.",
        &[&[
            "PaymentsForRepurchaseOfCommonStock",
            "ifrs:PaymentsToAcquireOrRedeemEntitysShares",
        ]],
    ),
    balance(
        "cash",
        "Cash and cash equivalents.",
        &[
            &[
                "CashAndCashEquivalentsAtCarryingValue",
                "ifrs:CashAndCashEquivalents",
            ],
            &[
                "CashCashEquivalentsRestrictedCashAndRestrictedCashEquivalents",
                "CashAndDueFromBanks",
            ],
        ],
    ),
    balance(
        "current_assets",
        "Assets due within a year.",
        &[&["AssetsCurrent", "ifrs:CurrentAssets"]],
    ),
    balance("assets", "Total assets.", &[&["Assets", "ifrs:Assets"]]),
    balance(
        "current_liabilities",
        "Liabilities due within a year.",
        &[&["LiabilitiesCurrent", "ifrs:CurrentLiabilities"]],
    ),
    balance(
        "long_term_debt",
        "Long-term debt, without the part due within a year where that is stated.",
        &[
            &[
                "LongTermDebtNoncurrent",
                "ifrs:NoncurrentPortionOfNoncurrentBorrowings",
            ],
            &["LongTermDebt"],
        ],
    ),
    balance(
        "liabilities",
        "Total liabilities.",
        &[&["Liabilities", "ifrs:Liabilities"]],
    ),
    balance(
        "equity",
        "Equity of the company's owners; including minorities only where no other is stated.",
        &[
            &["StockholdersEquity", "ifrs:EquityAttributableToOwnersOfParent"],
            &[
                "StockholdersEquityIncludingPortionAttributableToNoncontrollingInterest",
                "ifrs:Equity",
            ],
        ],
    ),
];
