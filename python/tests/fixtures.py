"""Made-up DMD files in the three layouts the feeds use. Instruments, prices, sizes, times and
identifiers are invented; only the headings follow the published layouts."""

PRE = """distributionTime;instrumentId;sourceVenue;bidMarketSize;bidLimitPrice;bidYield;bidLimitSize;offerMarketSize;offerLimitPrice;offerYield;offerLimitSize;orderBookType;instrumentIdentificationCode
2026-01-05T10:00:01.000000100Z;1;5;0;100.00;0;500;0;100.50;0;400;3;ZZ0000000001
2026-01-05T10:00:02.000000200Z;2;5;0;0;0;0;0;20.25;0;300;3;ZZ0000000002
2026-01-05T10:00:30.000000300Z;1;5;0;100.10;0;200;0;100.40;0;100;3;ZZ0000000001
"""

POST_UK = """distributionTime;sourceVenue;instrumentId;transactionIdentificationCode;mifidPrice;mifidQuantity;tradingDateAndTime;instrumentIdentificationCodeType;instrumentIdentificationCode;priceNotation;priceCurrency;notionalAmount;notionalCurrency;venueOfExecution;publicationDateAndTime;transactionToBeCleared;measurementUnit;quantityInMeasurementUnit;type;mifidFlags
2026-01-05T10:01:00.000000100Z;1;7;T-0001;10;100;2026-01-05T10:01:00.000000050Z;;ZZ0000000001;;GBP;;;XLON;2026-01-05T10:01:00.000000100Z;0;;;;RFPT,,,ALGO,,,
2026-01-05T10:01:20.000000100Z;1;7;T-0002;12;50;2026-01-05T10:01:20.000000050Z;;ZZ0000000001;;GBP;;;XLON;2026-01-05T10:01:20.000000100Z;0;;;;,,,,,,
2026-01-05T10:01:30.000000100Z;1;7;T-0003;99.5;2000;2026-01-05T10:01:30.000000050Z;;ZZ0000000009;PERC;GBP;;;XLON;2026-01-05T10:01:30.000000100Z;0;;;;,,,,,,
2026-01-05T10:01:40.000000100Z;1;7;T-0004;11;30;2026-01-05T10:01:40.000000050Z;;ZZ0000000001;;EUR;;;XLON;2026-01-05T10:01:40.000000100Z;0;;;;,,,,,,
2026-01-05T10:01:45.000000100Z;1;7;T-0005;;100;2026-01-05T10:01:45.000000050Z;;ZZ0000000001;;GBP;;;XLON;2026-01-05T10:01:45.000000100Z;0;;;;,,,,,,
"""

POST_EU = """Trading date and time;Instrument identification code;Price;Price currency;Price notation;Quantity;Venue of execution;Publication date and time;Venue of Publication;Transaction identification code;Flags;Trading systems
2025-07-01T09:00:00.000000Z;ZZ0000000003;19.5;EUR;;7;TQEM;2026-01-05T10:02:00.000000100Z;TQEM;T-1001;RFPT,,,ALGO,,,;CLOB
"""
